// Tauri commands, split out of lib.rs. Pulled in with include!("commands.rs") so they stay in the crate root module
// (same visibility, same generate_handler! names). Order is the same as in the old lib.rs.

#[tauri::command]
fn get_bubble_opacity(id: u32) -> Option<u32> { Some(bubble_effective_opacity(id)) }

#[tauri::command]
fn set_bubble_opacity(app: tauri::AppHandle, id: u32, pct: u32) {
    bubble_opacity_map().lock().unwrap_or_else(|e| e.into_inner()).insert(id, pct.clamp(10, 100));
    push_bubble_overlay(&app);
}

#[tauri::command]
fn bubble_resize_preview(
    app: tauri::AppHandle,
    active_id: u32, bubble_id: u32, show: bool,
    x: f64, y: f64, w: f64, h: f64,
) -> Result<(), String> {
    let num = |v: f64| if v.is_finite() { v } else { 0.0 };
    if let Some(wv) = app.get_webview(&tab_label(active_id)) {
        let js = if show {
            {
                let z = tab_page_zoom(&app, active_id);
                format!(
                    "window.__qbResizePreview && window.__qbResizePreview({{x:{},y:{},w:{},h:{}}});",
                    num(x) / z, num(y) / z, num(w) / z, num(h) / z
                )
            }
        } else {
            "window.__qbResizePreview && window.__qbResizePreview(null);".to_string()
        };
        wv.eval(&js).map_err(|e| e.to_string())?;
    }
    if let Some(bv) = app.get_webview(&tab_label(bubble_id)) {
        if show { bv.hide().ok(); } else { bv.show().ok(); }
    }
    Ok(())
}

#[tauri::command]
async fn bubble_drag_preview(
    app: tauri::AppHandle, state: State<'_, TabState>,
    show: bool, restore: bool, x: f64, y: f64, w: f64, h: f64,
    cursor_x: Option<f64>,
) -> Result<Option<(f64, f64, f64, f64)>, String> {
    let active = *state.active.lock().unwrap();
    // The Rust drag moves the real bubble; a late preview call from the page would draw a stale outline.
    if show && !restore && bubble_drag_active_id().is_some() { return Ok(None); }
    bubble_drag_preview_apply(&app, active, show, restore, x, y, w, h, cursor_x)
}

fn bubble_drag_preview_apply(
    app: &tauri::AppHandle, active: u32,
    show: bool, restore: bool, x: f64, y: f64, w: f64, h: f64,
    cursor_x: Option<f64>,
) -> Result<Option<(f64, f64, f64, f64)>, String> {
    let app = app.clone();
    let Some(av) = app.get_webview(&tab_label(active)) else { return Ok(None) };
    if let Some(cwv) = chrome_wv(&app) {
        let hover = match cursor_x {
            Some(cx) if show && restore && cx.is_finite() => format!("{}", cursor_window_x(&app).unwrap_or(cx)),
            _ => "null".to_string(),
        };
        cwv.eval(&format!("window.__qbBubbleDropHover && window.__qbBubbleDropHover({});", hover)).ok();
    }
    if !show {
        av.eval("window.__qbResizePreview && window.__qbResizePreview(null);").ok();
        return Ok(None);
    }
    let num = |v: f64| if v.is_finite() { v } else { 0.0 };
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|c| c.manually_hidden.load(Ordering::SeqCst) || c.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    let off = if hidden { 0.0 } else { CHROME_WEBVIEW_HEIGHT };
    let (rx, ry, rw, rh) = if restore {
        full_tab_rect(&app).unwrap_or((num(x), num(y), num(w), num(h)))
    } else {
        let (ww, wh) = cur_window(&app)
            .and_then(|win| {
                let scale = win.scale_factor().unwrap_or(1.0);
                win.inner_size().ok().map(|s| s.to_logical::<f64>(scale))
            })
            .map(|l| (l.width, l.height))
            .unwrap_or((num(x) + num(w), num(y) + num(h)));
        clamp_bubble_rect(num(x), num(y), num(w), num(h), ww, wh)
    };
    let pz = tab_page_zoom(&app, active);
    av.eval(&format!(
        "window.__qbResizePreview && window.__qbResizePreview({{x:{},y:{},w:{},h:{}}});",
        rx / pz, (ry - off) / pz, rw / pz, rh / pz
    )).ok();
    Ok(Some((rx, ry, rw, rh)))
}

// ---- Rust-driven bubble drag -------------------------------------------
// The minimized tab's page only signals begin/end; the OS cursor is polled
// here so a heavy page's main thread never sits in the drag path.
struct BubbleDragState { id: u32, anchor: (f64, f64), rect: (f64, f64, f64, f64), last: Option<(bool, i32, i32)> }
static BUBBLE_DRAG: std::sync::Mutex<Option<BubbleDragState>> = std::sync::Mutex::new(None);
static BUBBLE_DRAG_GEN: AtomicU64 = AtomicU64::new(0);

/// True while this bubble is being dragged by the Rust drag loop. Everything that would hide it, re-place it,
/// rebuild it or draw its snapshot card must stand down during that time.
fn bubble_is_dragging(id: u32) -> bool {
    BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.id == id).unwrap_or(false)
}
fn bubble_drag_active_id() -> Option<u32> {
    BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.id)
}

fn bubble_drag_tick(app: &tauri::AppHandle) {
    let (id, anchor, r) = {
        let st = BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = st.as_ref() else { return };
        (s.id, s.anchor, s.rect)
    };
    let Some((cx, cy)) = cursor_window_xy(app) else { return };
    let restore = cy < chrome_h();
    // Only push to the webviews when something actually changed.
    let key = (restore, cx.round() as i32, cy.round() as i32);
    let prev_restore = {
        let mut st = BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = st.as_mut() else { return };
        if s.last == Some(key) { return; }
        let p = s.last.map(|l| l.0);
        s.last = Some(key);
        p
    };
    let active = *app.state::<TabState>().active.lock().unwrap();
    let (nx, ny) = (r.0 + (cx - anchor.0), r.1 + (cy - anchor.1));
    if restore {
        // Over the tab strip: show the "restore" outline in the active tab.
        let _ = bubble_drag_preview_apply(app, active, true, true, nx, ny, r.2, r.3, Some(cx));
        return;
    }
    if prev_restore != Some(false) {
        // Left the tab strip: clear the restore outline and chrome hover.
        let _ = bubble_drag_preview_apply(app, active, false, false, 0.0, 0.0, 0.0, 0.0, None);
    }
    // Move the bubble webview itself, natively. No page JS is involved, so a
    // heavy page (minimized or active) cannot slow the drag down.
    let (ww, wh) = cur_window(app)
        .and_then(|w| {
            let scale = w.scale_factor().unwrap_or(1.0);
            w.inner_size().ok().map(|s| s.to_logical::<f64>(scale))
        })
        .map(|l| (l.width, l.height))
        .unwrap_or((nx + r.2, ny + r.3));
    let (bx, by, bw, bh) = clamp_bubble_rect(nx, ny, r.2, r.3, ww, wh);
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(bx, by)),
            size: tauri::Size::Logical(LogicalSize::new(bw, bh)),
        }).ok();
        force_gtk_bounds(&wv, bx as i32, by as i32, bw as i32, bh as i32);
    }
}

#[tauri::command]
fn bubble_drag_begin(app: tauri::AppHandle, id: u32, x: f64, y: f64, w: f64, h: f64) -> Result<(), String> {
    let Some(anchor) = cursor_window_xy(&app) else {
        eprintln!(">>> QUARK_BUBBLE: drag begin could not read the cursor position");
        return Err("cursor position unavailable".into());
    };
    eprintln!(">>> QUARK_BUBBLE: drag begin id={} anchor=({:.0},{:.0})", id, anchor.0, anchor.1);
    *BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(BubbleDragState { id, anchor, rect: (x, y, w, h), last: None });
    // Holding the bubble counts as focus: no blur-to-snapshot, no health-check rebuild, no card at the old spot.
    bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).insert(id, std::time::Instant::now());
    bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
    *app.state::<FocusedBubble>().0.lock().unwrap() = Some(id);
    push_bubble_overlay(&app);
    let gen = BUBBLE_DRAG_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let started = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(16)).await;
            if BUBBLE_DRAG_GEN.load(Ordering::SeqCst) != gen { return; }
            if started.elapsed() > std::time::Duration::from_secs(60) { break; }
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || {
                if BUBBLE_DRAG_GEN.load(Ordering::SeqCst) == gen { bubble_drag_tick(&app3); }
            });
        }
        // Timed out without an end signal: drop the drag and clear the preview.
        if BUBBLE_DRAG_GEN.load(Ordering::SeqCst) == gen {
            BUBBLE_DRAG_GEN.fetch_add(1, Ordering::SeqCst);
            BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner()).take();
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || {
                let active = *app3.state::<TabState>().active.lock().unwrap();
                let _ = bubble_drag_preview_apply(&app3, active, false, false, 0.0, 0.0, 0.0, 0.0, None);
                relayout_minimized_bubbles(&app3);
            });
        }
    });
    Ok(())
}

#[tauri::command]
async fn bubble_drag_end(app: tauri::AppHandle) -> Result<(), String> {
    BUBBLE_DRAG_GEN.fetch_add(1, Ordering::SeqCst);
    let Some(st) = BUBBLE_DRAG.lock().unwrap_or_else(|e| e.into_inner()).take() else { return Ok(()) };
    // The drag is over: the startup grace for focus-time blurs no longer applies, so a click-out right after
    // releasing must send the bubble back to its snapshot immediately.
    bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).remove(&st.id);
    let cur = cursor_window_xy(&app);
    let active = *app.state::<TabState>().active.lock().unwrap();
    let _ = bubble_drag_preview_apply(&app, active, false, false, 0.0, 0.0, 0.0, 0.0, None);
    let Some((cx, cy)) = cur else { return Ok(()) };
    if cy < chrome_h() {
        drop_minimized_tab(app.clone(), st.id, Some(cx)).await
    } else {
        move_minimized_bubble(
            app.clone(), app.state::<MinimizedTabs>(), st.id,
            st.rect.0 + (cx - st.anchor.0), st.rect.1 + (cy - st.anchor.1), true,
        ).await
    }
}

#[tauri::command]
async fn notify_fullscreen(app: tauri::AppHandle, active: bool) -> Result<(), String> {
    let cv = app.state::<ChromeVisibility>();
    cv.fullscreen_active.store(active, Ordering::SeqCst);
    if let Some(win) = cur_window(&app) {
        let _ = win.set_fullscreen(active);
    }
    apply_chrome_hidden_state(&app);

    // The OS resizes the window a moment after set_fullscreen, and the normal resize handler ignores
    // changes under 48px, so relayout once the window has settled or the tab ends up a few px short.
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            if let Some(win) = cur_window(&app2) {
                if let Ok(size) = win.inner_size() {
                    let state = app2.state::<TabState>();
                    resize_all_tabs(&app2, &state, size);
                    resize_chrome_webview(&app2, size);
                }
            }
        }
    });
    Ok(())
}

#[tauri::command]
async fn toggle_sidebar(app: tauri::AppHandle, state: State<'_, TabState>, name: String) -> Result<(), String> {
    let safe_name = match name.as_str() {
        "bookmarks" | "history" | "offline" | "downloads" => name.as_str(),
        _ => return Err("invalid sidebar name".into()),
    };
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(&format!("window.__qbSidebar && window.__qbSidebar.toggle('{}');", safe_name)).ok();
    }
    Ok(())
}

#[tauri::command]
fn show_tab_context_menu(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let tab_json = {
        let tabs = state.tabs.lock().unwrap();
        let tab = tabs.iter().find(|t| t.id == id).ok_or("tab not found")?;
        serde_json::to_string(tab).map_err(|e| e.to_string())?
    };
    let active = *state.active.lock().unwrap();
    let is_active = active == id;
    let is_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);

    let v: serde_json::Value = serde_json::from_str(&tab_json).unwrap_or_default();
    let flag = |k: &str| v[k].as_bool().unwrap_or(false);
    let (muted, suspended, pinned, audio) =
        (flag("muted"), flag("suspended"), flag("pinned"), flag("audio_playing"));

    #[cfg(not(webkit))]
    {
        let use_native = std::env::var_os("QB_NATIVE_TAB_MENU").is_some();
        // The menu is drawn inside a tab's page. In a split that must be the pane under the pointer, with the position
        // shifted by where that pane starts, and the other pane must not keep a menu from earlier.
        let (menu_tab, pane_dx, pane_dy) = {
            let mut r = (active, 0.0f64, 0.0f64);
            if let (Some(sp), Some(full)) = (split_active(&app).filter(|s| s.win == tab_win(&app, active)), full_tab_rect(&app)) {
                let hit = [sp.first, sp.second].into_iter().find(|&p| {
                    let q = split_pane_rect(&sp, p, full);
                    x >= q.0 && x < q.0 + q.2 && y >= q.1 && y < q.1 + q.3
                }).unwrap_or(active);
                let q = split_pane_rect(&sp, hit, full);
                r = (hit, q.0 - full.0, q.1 - full.1);
                let other = if hit == sp.first { sp.second } else { sp.first };
                if let Some(ow) = app.get_webview(&tab_label(other)) {
                    ow.eval("window.__qbHideTabContextMenu && window.__qbHideTabContextMenu();").ok();
                }
            }
            r
        };
        let (x, y) = (x - pane_dx, y - pane_dy);
        if let Some(tab_wv) = app.get_webview(&tab_label(menu_tab)).filter(|_| !use_native) {
            let avoid = if is_minimized {
                let hidden = app.try_state::<ChromeVisibility>()
                    .map(|c| c.manually_hidden.load(Ordering::SeqCst) || c.fullscreen_active.load(Ordering::SeqCst))
                    .unwrap_or(false);
                let off = if hidden { 0.0 } else { CHROME_WEBVIEW_HEIGHT };
                compute_bubble_rects(&app).into_iter().find(|(bid, ..)| *bid == id)
                    .map(|(_, bx, by, bw, bh)| format!("{{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}}", bx - pane_dx, by - off - pane_dy, bw, bh))
                    .unwrap_or_else(|| "null".to_string())
            } else { "null".to_string() };
            let split_peer = split_partner(id).map(|p| p.to_string()).unwrap_or_else(|| "null".to_string());
            let js = format!(
                "window.__qbShowTabContextMenu && window.__qbShowTabContextMenu({}, {}, {}, {}, {}, {}, {});",
                x, y, tab_json, is_active, is_minimized, avoid, split_peer
            );
            if tab_wv.eval(&js).is_ok() {
                return Ok(());
            }
        }
    }

    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(e) = show_native_tab_menu(&app2, id, x, y, is_active, is_minimized, muted, suspended, pinned, audio) {
            eprintln!(">>> TABCTX native menu failed: {e}");
        }
    });
    Ok(())
}

#[tauri::command]
fn toggle_chrome_devtools(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(wv) = chrome_wv(&app) {
        if wv.is_devtools_open() {
            wv.close_devtools();
        } else {
            wv.open_devtools();
        }
    }
    Ok(())
}

#[tauri::command]
fn bubble_pointer(
    app: tauri::AppHandle, id: u32, kind: String, fx: f64, fy: f64, dx: f64, dy: f64,
    key: Option<String>, code: Option<String>, mods: Option<u32>,
) -> Result<(), String> {
    if !matches!(kind.as_str(), "click" | "wheel" | "move" | "leave" | "key") { return Ok(()); }
    let num = |v: f64| if v.is_finite() { v } else { 0.0 };
    let Some(wv) = app.get_webview(&tab_label(id)) else { return Ok(()) };
    let payload = serde_json::json!({
        "kind": kind,
        "fx": num(fx).clamp(0.0, 1.0), "fy": num(fy).clamp(0.0, 1.0),
        "dx": num(dx), "dy": num(dy),
        "key": key.unwrap_or_default(), "code": code.unwrap_or_default(), "mods": mods.unwrap_or(0),
    });
    wv.eval(&format!("window.__qbBubbleInput && window.__qbBubbleInput({});", payload))
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn toggle_tab_mute(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<bool, String> {
    let (new_muted, audio_playing) = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs.iter_mut().find(|t| t.id == id).ok_or("tab not found")?;
        tab.muted = !tab.muted;
        (tab.muted, tab.audio_playing)
    };
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        set_native_mute(&wv, new_muted);
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!(
            "window.__qbUpdateTabAudioIcon && window.__qbUpdateTabAudioIcon({}, {}, {});",
            id, new_muted, audio_playing
        )).ok();
    }
    Ok(new_muted)
}

#[tauri::command]
async fn report_tab_audio(app: tauri::AppHandle, webview: tauri::Webview, playing: bool) -> Result<(), String> {
    let label = webview.label().to_string();
    let Some(id) = label.strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) else {
        return Ok(());
    };
    apply_tab_audio_state(&app, id, playing);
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

#[tauri::command]
fn flash_toast(app: tauri::AppHandle, message: String) -> Result<(), String> {
    if let Some(chrome_wv) = chrome_wv(&app) {
        let escaped = message.replace('\\', "\\\\").replace('\'', "\\'");
        chrome_wv.eval(&format!("window.flashShortcutToast && window.flashShortcutToast('{}');", escaped)).ok();
    }
    Ok(())
}

#[tauri::command]
async fn find_query(app: tauri::AppHandle, state: State<'_, TabState>, query: String) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {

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

#[tauri::command]
async fn show_recent_searches(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    items: Vec<String>,
    x: f64,
    y: f64,
    w: f64,
) -> Result<(), String> {
    if !(x.is_finite() && y.is_finite() && w.is_finite()) {
        return Ok(());
    }
    let active = *state.active.lock().unwrap();
    let local_y = (y - CHROME_WEBVIEW_HEIGHT).max(4.0);
    let items_js = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
    qb_eval_on_main(
        &app,
        &tab_label(active),
        format!(
            "window.__qbRecentSearches && window.__qbRecentSearches.show({}, {}, {}, {});",
            items_js, x, local_y, w
        ),
    );
    Ok(())
}

#[tauri::command]
async fn hide_recent_searches(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let labels: Vec<String> = state.tabs.lock().unwrap().iter().map(|t| tab_label(t.id)).collect();
    for label in labels {
        qb_eval_on_main(
            &app,
            &label,
            "window.__qbRecentSearches && window.__qbRecentSearches.hide();".to_string(),
        );
    }
    Ok(())
}

#[tauri::command]
async fn recent_search_pick(app: tauri::AppHandle, query: String) -> Result<(), String> {
    let query_js = serde_json::to_string(&query).unwrap_or_else(|_| "\"\"".to_string());
    qb_eval_on_main(
        &app,
        &chrome_label(cur_win()),
        format!("window.__qbRecentPick && window.__qbRecentPick({});", query_js),
    );
    Ok(())
}

#[tauri::command]
async fn recent_search_delete(app: tauri::AppHandle, query: String) -> Result<(), String> {
    let query_js = serde_json::to_string(&query).unwrap_or_else(|_| "\"\"".to_string());
    qb_eval_on_main(
        &app,
        &chrome_label(cur_win()),
        format!("window.__qbRecentDelete && window.__qbRecentDelete({});", query_js),
    );
    Ok(())
}

#[tauri::command]
async fn report_find_status(app: tauri::AppHandle, count: u32, index: u32) -> Result<(), String> {
    if let Some(chrome_wv) = chrome_wv(&app) {
        let status = if count > 0 { format!("{}/{}", index, count) } else { "0/0".to_string() };
        chrome_wv.eval(&format!(
            "(function(){{ var s = document.getElementById('q-find-status'); if (s) s.textContent = {}; }})();",
            serde_json::to_string(&status).unwrap_or_else(|_| "\"0/0\"".to_string())
        )).ok();
    }
    Ok(())
}

#[tauri::command]
fn rename_bookmark(app: tauri::AppHandle, state: State<CoreBookmarkState>, url: String, title: String) -> Result<(), String> {
    let mut list = state.list.lock().unwrap();
    if list.is_empty() { *list = load_bookmarks(&app); }
    if let Some(bm) = list.iter_mut().find(|b| b.url == url) {
        bm.title = title;
        save_bookmarks_to_disk(&app, &list);
        Ok(())
    } else {
        Err(format!("Bookmark not found: {}", url))
    }
}

#[tauri::command]
async fn get_system_stats(
    app: tauri::AppHandle,
    state: State<'_, SysMonitorState>,
    tab_state: State<'_, TabState>,
    exclude_self: Option<bool>,
) -> Result<SystemStats, String> {
    use sysinfo::{Pid, ProcessRefreshKind};
    MONITOR_POLL_MS.store(now_ms(), Ordering::SeqCst);

    let exclude_self = exclude_self.unwrap_or(false);
    let self_pid = if exclude_self {
        *state.system_monitor_pid.lock().unwrap()
    } else {
        None
    };

    let main_pid = Pid::from_u32(std::process::id());
    let narrow = ProcessRefreshKind::new().with_cpu().with_memory().with_disk_usage();

    let mut browser_pids = std::collections::HashSet::new();
    browser_pids.insert(main_pid);
    {
        let mut scan = sysinfo::System::new();
        scan.refresh_processes_specifics(ProcessRefreshKind::new());
        loop {
            let mut added = false;
            for (pid, proc_) in scan.processes() {
                if browser_pids.contains(pid) { continue; }
                if let Some(parent) = proc_.parent() {
                    if browser_pids.contains(&parent) {
                        browser_pids.insert(*pid);
                        added = true;
                    }
                }
            }
            if !added { break; }
        }
    }

    let pid_list: Vec<Pid> = browser_pids.iter().copied().collect();

    let mut sys = state.sys.lock().unwrap();
    sys.refresh_pids_specifics(&pid_list, narrow);
    let now = std::time::Instant::now();
    let elapsed_secs = state.last_sample.lock().unwrap()
        .replace(now)
        .map(|t| now.duration_since(t).as_secs_f64())
        .unwrap_or(1.0)
        .max(0.1);

    let mut cpu_percent = 0f32;
    let mut mem_used_kb = 0u64;
    let mut mem_rss_total_kb = 0u64;
    let mut mem_uss_total_kb = 0u64;
    let mut read_bytes = 0u64;
    let mut written_bytes = 0u64;
    let mut swap_kb_total = 0u64;

    let mut live_tab_pids: std::collections::HashSet<u32> = tab_state.tabs.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|t| !t.suspended)
        .filter_map(|t| t.pid)
        .collect();
    let chrome_pid = bar_pid();
    let monitor_pid = *state.system_monitor_pid.lock().unwrap();
    // With a renderer limit of 1 every tab (and the tab bar) lives in one shared renderer, so tabs never get their
    // own pid. Treat that renderer as belonging to the tabs, otherwise it all lands in "Tab bar (UI)" and each tab shows 0.
    // Use every web renderer (not one picked from a HashSet, whose order changes each call) and never skip it as the
    // "monitor's own" process: in this mode the monitor window shares the same renderer, so skipping it made the
    // numbers jump between the real size and almost nothing.
    let shared_pids: std::collections::BTreeSet<u32> = if RENDERER_LIMIT.load(Ordering::SeqCst) == 1 {
        // Only real renderer processes, and never the main app (bar_pid() can point at it).
        browser_pids.iter().map(|p| p.as_u32())
            .filter(|p| *p != main_pid.as_u32() && is_process_leader(*p) && is_web_process_pid(*p)).collect()
    } else { Default::default() };
    for p in &shared_pids { live_tab_pids.insert(*p); }
    let mut buckets: std::collections::BTreeMap<u8, (&'static str, u32, f32, u64, u64, u64)> = Default::default();

    let mut cpu_of: std::collections::HashMap<u32, f32> = std::collections::HashMap::new();
    for pid in &browser_pids {
        let pid_u32 = pid.as_u32();
        if self_pid == Some(pid_u32) && !shared_pids.contains(&pid_u32) { continue; }
        if !is_process_leader(pid_u32) { continue; }
        cpu_of.insert(pid_u32, proc_cpu_percent(pid_u32));
        if let Some(proc_) = sys.process(*pid) {
            let (pss_kb, rss_kb, uss_kb) = read_mem_all(pid_u32).unwrap_or_else(|| { let k = proc_.memory() / 1024; (k, k, k) });
            cpu_percent += cpu_of.get(&pid_u32).copied().unwrap_or(0.0);
            mem_used_kb += pss_kb;
            mem_rss_total_kb += rss_kb;
            mem_uss_total_kb += uss_kb;
            swap_kb_total += proc_vm_swap_kb(pid_u32).unwrap_or(0);
            if !live_tab_pids.contains(&pid_u32) {
                let name = proc_.name();
                let (order, label) = if pid_u32 == main_pid.as_u32() {
                    (0u8, "Main app")
                } else if Some(pid_u32) == chrome_pid {
                    (1, "Tab bar (UI)")
                } else if Some(pid_u32) == monitor_pid {
                    (2, "Monitor window")
                } else if name.contains("WebKitNetwork") || (!cfg!(webkit) && chromium_process_kind(pid_u32) == "network") {
                    (3, "Network")
                } else if name.contains("WebKitGPU") || (!cfg!(webkit) && chromium_process_kind(pid_u32) == "gpu-process") {
                    (4, "GPU")
                } else if name.contains("WebKitWebProc") || (!cfg!(webkit) && is_web_process_pid(pid_u32)) {
                    (5, "Web processes with no tab (workers, iframes)")
                } else {
                    (6, "Other")
                };
                let e = buckets.entry(order).or_insert((label, 0, 0.0, 0, 0, 0));
                e.1 += 1;
                e.2 += cpu_of.get(&pid_u32).copied().unwrap_or(0.0);
                e.3 += pss_kb;
                e.4 += rss_kb;
                e.5 += uss_kb;
            }
            let du = proc_.disk_usage();
            read_bytes += du.read_bytes;
            written_bytes += du.written_bytes;
        }
    }
    let mem_used_mb = mem_used_kb / 1024;
    let mem_used_rss_mb = mem_rss_total_kb / 1024;
    let mem_used_uss_mb = mem_uss_total_kb / 1024;

    let num_cores = sys.cpus().len().max(1) as f32;
    let cpu_percent = cpu_percent / num_cores;
    let mem_total_mb = sys.total_memory() / 1024 / 1024;

    let disk_read_kbps = (read_bytes as f64 / 1024.0) / elapsed_secs;
    let disk_write_kbps = (written_bytes as f64 / 1024.0) / elapsed_secs;
    

    let active_ids = all_active_ids(&app);
    // Single shared renderer: every live tab reports that renderer's pid, so the monitor's "Group by renderer"
    // shows one header row with the real numbers (it takes the max across the group, not the sum).
    let shared_report_pid: Option<u32> = shared_pids.iter().copied()
        .max_by_key(|p| read_pss_kb(*p).unwrap_or(0));
    let tabs: Vec<TabStat> = tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|t| {
        let live = !t.suspended;
        let eff_pid: Option<u32> = if live { t.pid.or(shared_report_pid) } else { t.pid };
        let (cpu_percent, mem_mb, mem_rss_mb, mem_uss_mb) = match (live, eff_pid) {
            (true, Some(pid)) => {
                let (p, r, u) = read_mem_all(pid).unwrap_or((0, 0, 0));
                (cpu_of.get(&pid).copied().unwrap_or_else(|| proc_cpu_percent(pid)) / num_cores, p / 1024, r / 1024, u / 1024)
            }
            _ => (0.0, 0, 0, 0),
        };
        let (tab_disk_read_kbps, tab_disk_write_kbps) = match (live, eff_pid) {
            (true, Some(pid)) => sys.process(Pid::from_u32(pid))
                .map(|p| {
                    let du = p.disk_usage();
                    (
                        (du.read_bytes as f64 / 1024.0) / elapsed_secs,
                        (du.written_bytes as f64 / 1024.0) / elapsed_secs,
                    )
                })
                .unwrap_or((0.0, 0.0)),
            _ => (0.0, 0.0),
        };
        TabStat {
            id: t.id,
            win: t.win,
            pid: eff_pid,
            title: t.title.clone(),
            url: t.url.clone(),
            active: active_ids.contains(&t.id),
            audio_playing: t.audio_playing,
            suspended: t.suspended,
            frozen: t.frozen,
            hard_frozen: is_hard_frozen(t.id),
            cpu_percent,
            mem_mb,
            mem_rss_mb,
            mem_uss_mb,
            disk_read_kbps: tab_disk_read_kbps,
            disk_write_kbps: tab_disk_write_kbps,swap_mb: match (live, eff_pid) {
                (true, Some(pid)) => proc_vm_swap_kb(pid).map(|kb| kb / 1024).unwrap_or(0),
                _ => 0,
            },
        }
    }).collect();

    for t in tabs.iter() {
        if shared_report_pid.is_none() && !t.suspended && t.pid.is_some() && tab_is_remote(&t.url) && !is_hard_frozen(t.id)
            && t.mem_mb < SUSPICIOUS_REMOTE_PSS_KB / 1024 && repair_allowed(t.id)
        {
            eprintln!(">>> QUARK_PID_RECHECK tab={} looks mismatched ({} MB for a web page), re-checking", t.id, t.mem_mb);
            schedule_pid_recheck(&app, t.id);
        }
    }

    if buckets.get(&5).map(|b| b.3 / 1024).unwrap_or(0) >= 64 {
        if let Some(t) = tabs.iter()
            .filter(|t| !t.suspended && t.pid.is_some() && tab_is_remote(&t.url) && !is_hard_frozen(t.id))
            .min_by_key(|t| t.mem_mb)
        {
            if repair_allowed(t.id) {
                eprintln!(">>> QUARK_PID_RECHECK tab={} re-checking: a large web process has no tab", t.id);
                schedule_pid_recheck(&app, t.id);
            }
        }
    }

    // Tabs sharing a renderer report the same process, so count each pid once.
    let mut seen_pid = std::collections::HashSet::new();
    let uniq: Vec<&TabStat> = tabs.iter().filter(|t| match t.pid { Some(p) => seen_pid.insert(p), None => true }).collect();
    let tabs_cpu: f32 = uniq.iter().map(|t| t.cpu_percent).sum();
    let tabs_mem: u64 = uniq.iter().map(|t| t.mem_mb).sum();
    let other_cpu_percent = (cpu_percent - tabs_cpu).max(0.0);
    let tabs_mem_rss: u64 = uniq.iter().map(|t| t.mem_rss_mb).sum();
    let tabs_mem_uss: u64 = uniq.iter().map(|t| t.mem_uss_mb).sum();
    let other_mem_mb = mem_used_mb.saturating_sub(tabs_mem);
    let other_mem_rss_mb = mem_used_rss_mb.saturating_sub(tabs_mem_rss);
    let other_mem_uss_mb = mem_used_uss_mb.saturating_sub(tabs_mem_uss);
    let other_disk_read_kbps = (disk_read_kbps - uniq.iter().map(|t| t.disk_read_kbps).sum::<f64>()).max(0.0);
    let other_disk_write_kbps = (disk_write_kbps - uniq.iter().map(|t| t.disk_write_kbps).sum::<f64>()).max(0.0);

    let other_breakdown: Vec<OtherStat> = buckets.into_values()
        .map(|(label, count, cpu, kb, rss_kb, uss_kb)| OtherStat {
            label: label.to_string(),
            count,
            cpu_percent: cpu / num_cores,
            mem_mb: kb / 1024,
            mem_rss_mb: rss_kb / 1024,
            mem_uss_mb: uss_kb / 1024,
        })
        .collect();

    drop(sys);
    let (gpu_percent, gpu_name) = get_nvidia_gpu_stats();
    let tabs_swap: u64 = uniq.iter().map(|t| t.swap_mb).sum();
let other_swap_mb = (swap_kb_total / 1024).saturating_sub(tabs_swap);

    let cg = tabs_cgroup_stats_mb();
    let main_pid = std::process::id();
    let main_rss_mb = read_self_rss_mb();
    let main_pss_mb = (read_pss_kb(main_pid).unwrap_or(0) / 1024) as u64;
    Ok(SystemStats { cpu_percent, mem_used_mb, mem_used_rss_mb, mem_used_uss_mb, other_mem_rss_mb, other_mem_uss_mb, mem_total_mb, disk_read_kbps, disk_write_kbps, gpu_percent, gpu_name, tabs, other_cpu_percent, other_mem_mb, other_disk_read_kbps, other_disk_write_kbps, other_breakdown, other_swap_mb, main_pid, main_rss_mb, main_pss_mb,
        tabs_cgroup_mb: cg.map(|c| c.0), tabs_cgroup_max_mb: cg.and_then(|c| c.1), tabs_cgroup_swap_mb: cg.map(|c| c.2) })
}

// All three memory figures for one process, in KB: (PSS, RSS, USS). The monitor graphs keep a history for each,
// so switching between them never starts a graph over.
// PSS: shared pages split between the processes that use them. RSS: everything resident, shared pages counted in
// full (VmRSS, what ps shows). USS: only pages private to the process (Private_Clean + Private_Dirty).
// smaps_rollup is refused for sandboxed renderers, so there PSS and USS both fall back to RssAnon + RssShmem.
fn read_mem_all(pid: u32) -> Option<(u64, u64, u64)> {
    let kb_of = |r: &str| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok();
    let (mut pss_total, mut pss_anon, mut pss_shmem, mut priv_dirty, mut smaps_rss) =
        (None::<u64>, None::<u64>, None::<u64>, None::<u64>, None::<u64>);
    if let Ok(c) = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", pid)) {
        for l in c.lines() {
            if let Some(r) = l.strip_prefix("Pss:") { pss_total = kb_of(r); }
            else if let Some(r) = l.strip_prefix("Pss_Anon:") { pss_anon = kb_of(r); }
            else if let Some(r) = l.strip_prefix("Pss_Shmem:") { pss_shmem = kb_of(r); }
            else if let Some(r) = l.strip_prefix("Private_Dirty:") { priv_dirty = kb_of(r); }
            else if let Some(r) = l.strip_prefix("Rss:") { smaps_rss = kb_of(r); }
        }
    }
    let (mut vm_rss, mut anon, mut shm) = (None::<u64>, 0u64, 0u64);
    if let Ok(c) = std::fs::read_to_string(format!("/proc/{}/status", pid)) {
        for l in c.lines() {
            if let Some(r) = l.strip_prefix("VmRSS:") { vm_rss = kb_of(r); }
            else if let Some(r) = l.strip_prefix("RssAnon:") { anon = kb_of(r).unwrap_or(0); }
            else if let Some(r) = l.strip_prefix("RssShmem:") { shm = kb_of(r).unwrap_or(0); }
        }
    }
    let own = if anon + shm > 0 { Some(anon + shm) } else { None };
    let pss_own = if pss_anon.is_some() || pss_shmem.is_some() {
        Some(pss_anon.unwrap_or(0) + pss_shmem.unwrap_or(0))
    } else {
        None
    };
    let pss = pss_own.or(own).or(pss_total)?;
    let rss = vm_rss.or(smaps_rss).unwrap_or(pss);
    let uss = priv_dirty.or(own).unwrap_or(pss);
    Some((pss, rss, uss))
}
// ---- System-wide network throughput (from /proc/net/dev) ----
#[derive(serde::Serialize)]
struct TabNet { id: u32, down_kbps: f64, up_kbps: f64 }
#[derive(serde::Serialize)]
struct NetStats { down_kbps: f64, up_kbps: f64, tabs: Vec<TabNet> }

static NET_LAST: std::sync::Mutex<Option<(std::time::Instant, u64, u64)>> = std::sync::Mutex::new(None);

// ---- Per-tab network bytes, counted from the DevTools Network events each tab's observer already receives ----
// tab id -> (bytes downloaded, bytes uploaded) since the tab opened.
static NET_TAB: std::sync::Mutex<Option<std::collections::HashMap<u32, (u64, u64)>>> = std::sync::Mutex::new(None);
// "tab:requestId" -> body bytes already counted for that request (reconciled when the request finishes).
static NET_REQ: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> = std::sync::Mutex::new(None);
// Previous sample for the rate calculation.
static NET_TAB_LAST: std::sync::Mutex<Option<(std::time::Instant, std::collections::HashMap<u32, (u64, u64)>)>> = std::sync::Mutex::new(None);

#[allow(dead_code)]
fn net_tab_add(id: u32, down: u64, up: u64) {
    if down == 0 && up == 0 { return; }
    let mut g = NET_TAB.lock().unwrap_or_else(|e| e.into_inner());
    let e = g.get_or_insert_with(Default::default).entry(id).or_insert((0, 0));
    e.0 += down;
    e.1 += up;
}

// Called from the per-tab DevTools observer for every event. Download = bytes on the wire for responses
// (header bytes are added when the request finishes), upload = request line, headers and body (estimated from
// what DevTools reports), plus WebSocket frames both ways.
#[allow(dead_code)]
fn net_track_event(id: u32, method: &str, params: &[u8]) {
    if !matches!(method,
        "Network.dataReceived" | "Network.loadingFinished" | "Network.loadingFailed" | "Network.requestWillBeSent"
        | "Network.webSocketFrameReceived" | "Network.webSocketFrameSent") { return; }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(params) else { return };
    let key = format!("{}:{}", id, v["requestId"].as_str().unwrap_or(""));
    match method {
        "Network.dataReceived" => {
            let enc = v["encodedDataLength"].as_u64().unwrap_or(0);
            let len = if enc > 0 { enc } else { v["dataLength"].as_u64().unwrap_or(0) };
            {
                let mut g = NET_REQ.lock().unwrap_or_else(|e| e.into_inner());
                let m = g.get_or_insert_with(Default::default);
                if m.len() > 20_000 { m.clear(); }
                *m.entry(key).or_insert(0) += len;
            }
            net_tab_add(id, len, 0);
        }
        "Network.loadingFinished" => {
            let total = v["encodedDataLength"].as_u64().unwrap_or(0);
            let seen = NET_REQ.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&key)).unwrap_or(0);
            net_tab_add(id, total.saturating_sub(seen), 0);
        }
        "Network.loadingFailed" => {
            if let Some(m) = NET_REQ.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&key); }
        }
        "Network.requestWillBeSent" => {
            let r = &v["request"];
            let mut n = (r["method"].as_str().map(|s| s.len()).unwrap_or(3) + r["url"].as_str().map(|s| s.len()).unwrap_or(0) + 12) as u64;
            if let Some(h) = r["headers"].as_object() {
                for (k, val) in h { n += (k.len() + val.as_str().map(|s| s.len()).unwrap_or(0) + 4) as u64; }
            }
            n += r["postData"].as_str().map(|s| s.len()).unwrap_or(0) as u64;
            net_tab_add(id, 0, n);
        }
        "Network.webSocketFrameReceived" => {
            net_tab_add(id, v["response"]["payloadData"].as_str().map(|s| s.len()).unwrap_or(0) as u64, 0);
        }
        "Network.webSocketFrameSent" => {
            net_tab_add(id, 0, v["response"]["payloadData"].as_str().map(|s| s.len()).unwrap_or(0) as u64);
        }
        _ => {}
    }
}

fn read_net_totals() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/net/dev").ok()?;
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in s.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim();
        if name == "lo" || name.starts_with("veth") || name.starts_with("docker") || name.starts_with("br-") { continue; }
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 9 { continue; }
        rx += f[0].parse::<u64>().unwrap_or(0);
        tx += f[8].parse::<u64>().unwrap_or(0);
    }
    Some((rx, tx))
}

#[tauri::command]
fn get_net_stats(tab_state: State<'_, TabState>) -> Result<NetStats, String> {
    let (rx, tx) = read_net_totals().ok_or("cannot read /proc/net/dev")?;
    let now = std::time::Instant::now();

    // Per-tab rates: counters of tabs that no longer exist are dropped, the rest become KB/s since the last call.
    let live: std::collections::HashSet<u32> = tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|t| t.id).collect();
    let cur: std::collections::HashMap<u32, (u64, u64)> = {
        let mut g = NET_TAB.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(Default::default);
        m.retain(|id, _| live.contains(id));
        m.clone()
    };
    let prev_tabs = NET_TAB_LAST.lock().unwrap_or_else(|e| e.into_inner()).replace((now, cur.clone()));
    let tabs: Vec<TabNet> = match prev_tabs {
        Some((t, prev)) => {
            let secs = now.duration_since(t).as_secs_f64().max(0.1);
            live.iter().map(|id| {
                let (d, u) = cur.get(id).copied().unwrap_or((0, 0));
                let (pd, pu) = prev.get(id).copied().unwrap_or((d, u));
                TabNet { id: *id, down_kbps: (d.saturating_sub(pd) as f64 / 1024.0) / secs, up_kbps: (u.saturating_sub(pu) as f64 / 1024.0) / secs }
            }).collect()
        }
        None => live.iter().map(|id| TabNet { id: *id, down_kbps: 0.0, up_kbps: 0.0 }).collect(),
    };

    let mut last = NET_LAST.lock().unwrap_or_else(|e| e.into_inner());
    let prev = last.replace((now, rx, tx));
    Ok(match prev {
        Some((t, prx, ptx)) => {
            let secs = now.duration_since(t).as_secs_f64().max(0.1);
            NetStats {
                tabs,
                down_kbps: (rx.saturating_sub(prx) as f64 / 1024.0) / secs,
                up_kbps: (tx.saturating_sub(ptx) as f64 / 1024.0) / secs,
            }
        }
        None => NetStats { down_kbps: 0.0, up_kbps: 0.0, tabs },
    })
}

// Same actions as the native monitor menu (hardfreeze, softfreeze, suspend, end), called from the page's own menu.
#[tauri::command]
fn monitor_tab_action(app: tauri::AppHandle, action: String, id: u32) -> Result<(), String> {
    if !matches!(action.as_str(), "hardfreeze" | "softfreeze" | "suspend" | "end") {
        return Err(format!("unknown action '{}'", action));
    }
    handle_monitor_menu_action(app, action, id);
    Ok(())
}

#[tauri::command]
fn show_monitor_tab_menu(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    _x: f64,
    _y: f64,
) -> Result<(), String> {
    let (suspended, soft_frozen, pinned, audio) = {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let t = tabs.iter().find(|t| t.id == id).ok_or("tab not found")?;
        (t.suspended, t.frozen, t.pinned, t.audio_playing)
    };
    let active = *state.active.lock().unwrap_or_else(|e| e.into_inner());
    let is_active = active == id;
    let is_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    let hard_frozen = is_hard_frozen(id);

    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(window) = app2.get_window("system-monitor") else { return; };
        let mk = |action: &str, label: &str, enabled: bool| {
            MenuItemBuilder::with_id(format!("monctx:{action}:{id}"), label)
                .enabled(enabled)
                .build(&app2)
        };
        let build = || -> tauri::Result<()> {
            let can_suspend = !(is_active || is_minimized || pinned || audio);
            let menu = MenuBuilder::new(&app2)
                .item(&mk(
                    "hardfreeze",
                    if hard_frozen { "Unfreeze (hard)" } else { "Hard freeze" },
                    hard_frozen || (!suspended && !is_active),
                )?)
                .item(&mk(
                    "softfreeze",
                    if soft_frozen { "Unfreeze (soft)" } else { "Soft freeze" },
                    !suspended && !hard_frozen,
                )?)
                .item(&mk(
                    "suspend",
                    if suspended { "Resume tab (reload)" } else { "Suspend tab (free memory)" },
                    suspended || can_suspend,
                )?)
                .separator()
                .item(&mk("end", "End tab", true)?)
                .build()?;
            menu.popup(window)
        };
        if let Err(e) = build() {
            eprintln!(">>> MONCTX native menu failed: {e}");
        }
    });
    Ok(())
}

#[tauri::command]
fn chrome_heartbeat(webview: tauri::Webview) {
    if webview.label() == "chrome" {
        if BAR_BEAT_MS.swap(now_ms(), Ordering::SeqCst) == 0 { eprintln!(">>> QUARK_BAR: first heartbeat received"); }
    }
}

static MONITOR_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static MONITOR_TOGGLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Bumped on every toggle. A delayed refocus from an earlier "show" checks it, so it can never fire after the
// monitor was hidden again (set_focus on a hidden window presents it, which looked like "hide does nothing").
static MONITOR_FOCUS_GEN: AtomicU64 = AtomicU64::new(0);
static MONITOR_WIN_GEN: AtomicU64 = AtomicU64::new(0);

// Tauri's set_focus() focuses the native window, but CEF can still have its browser unfocused, in which case no key
// event ever reaches the page or the key hook. Ask the browser host directly.
#[cfg(not(webkit))]
fn qb_cef_focus(wv: &tauri::Webview) {
    use tauri_runtime_cef::cef::{ImplBrowser, ImplBrowserHost};
    use tauri_runtime_cef::WebviewCefExt;
    let _ = wv.with_cef_webview(move |w| {
        if let Some(h) = w.browser().host() {
            h.set_focus(1);
        }
    });
}

fn qb_cef_refocus(wv: &tauri::Webview) {
    #[cfg(not(webkit))]
    {
        use tauri_runtime_cef::cef::{ImplBrowser, ImplBrowserHost};
        use tauri_runtime_cef::WebviewCefExt;
        let _ = wv.with_cef_webview(move |w| {
            if let Some(h) = w.browser().host() {
                h.set_focus(0);
                h.set_focus(1);
            }
        });
    }
    #[cfg(webkit)]
    {
        let _ = wv;
    }
}

fn qb_is_secondary_webview(app: &tauri::AppHandle, label: &str) -> bool {
    if label == "system-monitor" { return true; }
    if let Some(n) = label.strip_prefix("chrome-").and_then(|s| s.parse::<u32>().ok()) {
        return n != 0;
    }
    if let Some(id) = label.strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) {
        return tab_win(app, id) != 0;
    }
    false
}

fn monitor_recently_active(app: &tauri::AppHandle) -> bool {
    !MONITOR_HIDDEN.load(Ordering::SeqCst)
        && app.get_webview_window("system-monitor").is_some()
        && now_ms().saturating_sub(MONITOR_OPENED_MS.load(Ordering::SeqCst)) < 2_000
}

fn qb_focus_monitor_soon(app: &tauri::AppHandle) {
    let gen = MONITOR_FOCUS_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let a = app.clone();
    tauri::async_runtime::spawn(async move {
        for delay in [150u64, 450, 900] {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            if MONITOR_FOCUS_GEN.load(Ordering::SeqCst) != gen || MONITOR_HIDDEN.load(Ordering::SeqCst) { return; }
            let a2 = a.clone();
            let _ = a.run_on_main_thread(move || {
                if MONITOR_FOCUS_GEN.load(Ordering::SeqCst) != gen || MONITOR_HIDDEN.load(Ordering::SeqCst) { return; }
                if let Some(w) = a2.get_webview_window("system-monitor") {
                    if !w.is_focused().unwrap_or(false) { let _ = w.set_focus(); }
                }
                if let Some(wv) = a2.get_webview("system-monitor") { qb_cef_focus(&wv); }
            });
        }
    });
}

#[tauri::command]
fn open_system_monitor_window(app: tauri::AppHandle) -> Result<(), String> {
    eprintln!(">>> MONITOR: toggle called (window exists={}, hidden_flag={}, ms since last toggle={})",
        app.get_webview_window("system-monitor").is_some(),
        MONITOR_HIDDEN.load(Ordering::SeqCst),
        now_ms().saturating_sub(MONITOR_TOGGLE_MS.load(Ordering::SeqCst)));
    let now = now_ms();
    if now.saturating_sub(MONITOR_TOGGLE_MS.load(Ordering::SeqCst)) < 300 { return Ok(()); }
    MONITOR_TOGGLE_MS.store(now, Ordering::SeqCst);

    if let Some(existing) = app.get_webview_window("system-monitor") {
        let minimized = MONITOR_HIDDEN.load(Ordering::SeqCst) || existing.is_minimized().unwrap_or(false);
        if !minimized {
            eprintln!(">>> MONITOR: minimize");
            MONITOR_FOCUS_GEN.fetch_add(1, Ordering::SeqCst);
            MONITOR_HIDDEN.store(true, Ordering::SeqCst);
            let r = existing.minimize();
            eprintln!(">>> MONITOR: minimize() -> {:?}", r);
        } else {
            eprintln!(">>> MONITOR: restore");
            MONITOR_HIDDEN.store(false, Ordering::SeqCst);
            MONITOR_OPENED_MS.store(now_ms(), Ordering::SeqCst);
            let r = existing.unminimize();
            let _ = existing.show();
            eprintln!(">>> MONITOR: unminimize() -> {:?}", r);
            let app_u = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(wv) = app_u.get_webview("system-monitor") { qb_cef_unhide(&wv); }
            });
            let _ = existing.set_focus();
            qb_focus_monitor_soon(&app);
        }
        return Ok(());
    }
    eprintln!(">>> MONITOR: create");
    MONITOR_HIDDEN.store(false, Ordering::SeqCst);
    let my_gen = MONITOR_WIN_GEN.fetch_add(1, Ordering::SeqCst) + 1;

    #[cfg(webkit)]
    let (main_pid, pids_before, excluded_pids) = {
        let main_pid = std::process::id();
        let pids_before: std::collections::HashSet<u32> =
            STARTUP_CHILD_PIDS.get().cloned().unwrap_or_default();
        let mut excluded_pids: std::collections::HashSet<u32> = {
            let tab_state = app.state::<TabState>();
            let pids = tab_state.tabs.lock().unwrap().iter().filter_map(|t| t.pid).collect();
            pids
        };
        if let Some(cp) = bar_pid() {
            excluded_pids.insert(cp);
        }
        (main_pid, pids_before, excluded_pids)
    };

    tauri::WebviewWindowBuilder::new(
        &app,
        "system-monitor",
        tauri::WebviewUrl::App("system-monitor.html".into()),
    )
    .title("System Monitor")
    .inner_size(570.0, 460.0)
    .min_inner_size(490.0, 320.0)
    .resizable(true)
    .devtools(true)
    .incognito(std::env::var_os("QB_MONITOR_SHARED_CTX").is_none())
    .build()
    .map_err(|e| e.to_string())?;
    MONITOR_OPENED_MS.store(now_ms(), Ordering::SeqCst);

    #[cfg(webkit)]
    {
        use sysinfo::System;
        let sys_monitor_state = app.state::<SysMonitorState>();
        std::thread::sleep(std::time::Duration::from_millis(400));
        let mut s_after = System::new_all();
        s_after.refresh_all();
        let child_pid = discover_leaf_child_pid(&s_after, main_pid, &pids_before, &excluded_pids);
        *sys_monitor_state.system_monitor_pid.lock().unwrap() = child_pid.map(resolve_tgid);
    }

    #[cfg(not(webkit))]
    {
        let app_probe = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1200));
            for _ in 0..6 {
                let Some(win) = app_probe.get_webview_window("system-monitor") else { return };
                if let Some(pid) = probe_monitor_renderer_pid(&win) {
                    if app_probe.get_webview_window("system-monitor").is_some() {
                        eprintln!(">>> QUARK_MONITOR_PID: system monitor renderer is pid {}", pid);
                        if Some(pid) == bar_pid() { eprintln!(">>> QUARK_MONITOR_PID: WARNING monitor shares the tab bar's renderer"); }
                        *app_probe.state::<SysMonitorState>().system_monitor_pid.lock().unwrap() = Some(pid);
                    }
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
            eprintln!(">>> QUARK_MONITOR_PID: could not identify the monitor's renderer; 'Exclude monitor' will have no effect");
        });
    }

    if let Some(win) = app.get_webview_window("system-monitor") {
        let _ = win.show();
        qb_focus_monitor_soon(&app);
        let app_for_close = app.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::Focused(true) = event {
                eprintln!(">>> MONITOR: native Focused(true)");
                MONITOR_HIDDEN.store(false, Ordering::SeqCst);
                MONITOR_OPENED_MS.store(now_ms(), Ordering::SeqCst);
                let gen = MONITOR_FOCUS_GEN.load(Ordering::SeqCst);
                let a = app_for_close.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    if MONITOR_FOCUS_GEN.load(Ordering::SeqCst) != gen { return; }
                    let a2 = a.clone();
                    let _ = a.run_on_main_thread(move || {
                        if MONITOR_FOCUS_GEN.load(Ordering::SeqCst) != gen { return; }
                        if let Some(wv) = a2.get_webview("system-monitor") {
                            qb_cef_unhide(&wv);
                            qb_cef_refocus(&wv);
                        }
                    });
                });
            }
            if let tauri::WindowEvent::Destroyed = event {
                if MONITOR_WIN_GEN.load(Ordering::SeqCst) != my_gen {
                    eprintln!(">>> MONITOR: destroyed (stale window, ignored)");
                    return;
                }
                eprintln!(">>> MONITOR: destroyed");
                MONITOR_HIDDEN.store(false, Ordering::SeqCst);
                let sys_monitor_state = app_for_close.state::<SysMonitorState>();
                *sys_monitor_state.system_monitor_pid.lock().unwrap() = None;
            }
        });
    }

    Ok(())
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
    let group = list.iter().find(|b| b.url == url).map(|b| b.group.clone()).unwrap_or_default();
    list.retain(|b| b.url != url);
    list.push(BookmarkItem { title, url, group });
    save_bookmarks_to_disk(&app, &list);
}

#[tauri::command]
fn set_bookmark_group(app: tauri::AppHandle, url: String, group: String, state: State<'_, CoreBookmarkState>) -> Result<(), String> {
    let group: String = group.trim().chars().take(80).collect();
    let mut list = state.list.lock().unwrap();
    if list.is_empty() { *list = load_bookmarks(&app); }
    match list.iter_mut().find(|b| b.url == url) {
        Some(b) => { b.group = group; }
        None => return Err(format!("Bookmark not found: {}", url)),
    }
    save_bookmarks_to_disk(&app, &list);
    Ok(())
}

#[tauri::command]
fn rename_bookmark_group(app: tauri::AppHandle, old: String, new: String, state: State<'_, CoreBookmarkState>) -> Result<(), String> {
    let new: String = new.trim().chars().take(80).collect();
    let mut list = state.list.lock().unwrap();
    if list.is_empty() { *list = load_bookmarks(&app); }
    for b in list.iter_mut().filter(|b| b.group == old) { b.group = new.clone(); }
    save_bookmarks_to_disk(&app, &list);
    Ok(())
}

#[tauri::command]
fn delete_bookmark_group(app: tauri::AppHandle, name: String, remove_bookmarks: bool, state: State<'_, CoreBookmarkState>) -> Result<(), String> {
    let mut list = state.list.lock().unwrap();
    if list.is_empty() { *list = load_bookmarks(&app); }
    if remove_bookmarks {
        list.retain(|b| b.group != name);
    } else {
        for b in list.iter_mut().filter(|b| b.group == name) { b.group = String::new(); }
    }
    save_bookmarks_to_disk(&app, &list);
    Ok(())
}

#[tauri::command]
fn delete_bookmark(app: tauri::AppHandle, url: String, state: State<'_, CoreBookmarkState>) {
    let mut list = state.list.lock().unwrap();
    list.retain(|b| b.url != url);
    save_bookmarks_to_disk(&app, &list);
}

#[tauri::command]
fn get_current_monitor_bounds(app: tauri::AppHandle, window: tauri::Window) -> Result<(i32, i32, i32, i32), String> {

    if let Some(known) = app.try_state::<KnownMaximizedBounds>() {
        if let Some(bounds) = *known.0.lock().unwrap() {
            return Ok(bounds);
        }
    }

    #[cfg(webkit)]
    {

        if let Some(wv) = chrome_wv(&app) {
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

    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no current monitor".to_string())?;
    let pos = monitor.position();
    let size = monitor.size();
    Ok((pos.x, pos.y, size.width as i32, size.height as i32))
}


#[cfg(not(webkit))]
#[tauri::command]
fn toggle_maximize_native(app: tauri::AppHandle) -> Result<bool, String> {
    let win = cur_window(&app).ok_or("main window not found")?;
    if win.is_maximized().map_err(|e| e.to_string())? {
        win.unmaximize().map_err(|e| e.to_string())?;
        Ok(false)
    } else {
        win.maximize().map_err(|e| e.to_string())?;
        Ok(true)
    }
}


#[cfg(not(webkit))]
#[tauri::command]
fn start_resize_native(
    app: tauri::AppHandle,
    _state: State<'_, TabState>,
    direction: String,
) -> Result<(), String> {
    use tauri_runtime::ResizeDirection;
    let dir = match direction.as_str() {
        "North" => ResizeDirection::North,
        "South" => ResizeDirection::South,
        "East" => ResizeDirection::East,
        "West" => ResizeDirection::West,
        "NorthWest" => ResizeDirection::NorthWest,
        "NorthEast" => ResizeDirection::NorthEast,
        "SouthWest" => ResizeDirection::SouthWest,
        "SouthEast" => ResizeDirection::SouthEast,
        other => return Err(format!("unknown direction '{}'", other)),
    };
    let win = cur_window(&app).ok_or("main window not found")?;
    if win.is_maximized().unwrap_or(false) {
        win.unmaximize().map_err(|e| e.to_string())?;
    }
    win.start_resize_dragging(dir).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_main_window_rect(window: tauri::Window) -> Result<(f64, f64, f64, f64), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let pos = window.outer_position().map_err(|e| e.to_string())?.to_logical::<f64>(scale);
    let size = window.inner_size().map_err(|e| e.to_string())?.to_logical::<f64>(scale);
    Ok((pos.x, pos.y, size.width, size.height))
}

#[tauri::command]
fn resize_window_manual(
    app: tauri::AppHandle,
    window: tauri::Window,
    state: State<'_, TabState>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<(), String> {
    let w = w.max(QB_MAIN_WINDOW_MIN_W);
    let h = h.max(QB_MAIN_WINDOW_MIN_H);

    #[cfg(webkit)]
    {
        let scale = window.scale_factor().map_err(|e| e.to_string())?;
        let pw = (w * scale) as u32;
        let ph = (h * scale) as u32;
        let physical = tauri::PhysicalSize::new(pw, ph);
        resize_all_tabs(&app, &state, physical);
        resize_chrome_webview(&app, physical);
    }
    #[cfg(not(webkit))]
    {
        let _ = (&app, &state);
    }

    window.set_position(tauri::Position::Logical(LogicalPosition::new(x, y)))
        .map_err(|e| e.to_string())?;
    window.set_size(tauri::Size::Logical(LogicalSize::new(w, h)))
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn edge_resize_begin(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    window: tauri::Window,
    state: State<'_, TabState>,
    probe: bool,
) -> Result<Option<(f64, f64, f64, f64)>, String> {
    let active = *state.active.lock().unwrap();
    if webview.label() != tab_label(active).as_str() {
        eprintln!(">>> QUARK_EDGE: declined - caller label '{}' is not the active tab '{}'", webview.label(), tab_label(active));
        return Ok(None);
    }
    let minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&active))
        .unwrap_or(false);
    let fullscreen = app.try_state::<ChromeVisibility>()
        .map(|c| c.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    let devtools_h = app.try_state::<ActiveDevtoolsHeight>()
        .map(|d| *d.0.lock().unwrap())
        .unwrap_or(0.0);
    let maximized = window.is_maximized().unwrap_or(false);
    if minimized || fullscreen || maximized || devtools_h > 0.0 {
        eprintln!(">>> QUARK_EDGE: declined - minimized={} fullscreen={} maximized={} devtools_h={}", minimized, fullscreen, maximized, devtools_h);
        return Ok(None);
    }
    if probe {
        return Ok(Some((0.0, 0.0, 0.0, 0.0)));
    }

    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let pos = window.outer_position().map_err(|e| e.to_string())?.to_logical::<f64>(scale);
    let size = window.inner_size().map_err(|e| e.to_string())?.to_logical::<f64>(scale);
    eprintln!(">>> QUARK_EDGE: begin ok, window rect = {},{} {}x{}", pos.x, pos.y, size.width, size.height);
    Ok(Some((pos.x, pos.y, size.width, size.height)))
}

#[tauri::command]
fn move_window_manual(app: tauri::AppHandle, window: tauri::Window, x: f64, y: f64, win: Option<u32>) -> Result<(), String> {
    let target = match win {
        Some(n) => app.get_window(&win_label(n)).ok_or_else(|| "no such window".to_string())?,
        None => window,
    };
    target
        .set_position(tauri::Position::Logical(LogicalPosition::new(x, y)))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn log_chrome_js_error(message: String) {
    eprintln!("[CHROME_JS ERROR] {}", message);
}

#[tauri::command]
async fn probe_tab_hang(app: tauri::AppHandle, seconds: Option<u64>) -> Result<String, String> {
    let secs = seconds.unwrap_or(15).clamp(3, 120);
    let id = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let wv = app.get_webview(&tab_label(id)).ok_or_else(|| format!("tab {} has no webview", id))?;
    let on_remote_page = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|t| t.id == id).map(|t| tab_is_remote(&t.url)).unwrap_or(false);
    if !on_remote_page {
        eprintln!(">>> QUARK_PROBE[hang]: note - tab {} is on a local page; its heartbeat/process may be shared with the tab bar", id);
    }
    wv.eval(&format!(
        "(function(){{ var end = Date.now() + {}; while (Date.now() < end) {{}} }})();",
        secs * 1000
    )).map_err(|e| e.to_string())?;
    eprintln!(">>> QUARK_PROBE[hang]: blocking tab {} for {}s (expect 'not responding' after ~8s)", id, secs);
    probe_watch(app, id, secs, "hang");
    Ok(format!("tab {} will be unresponsive for {}s", id, secs))
}

#[tauri::command]
async fn probe_tab_cpu(app: tauri::AppHandle, seconds: Option<u64>, threads: Option<u32>) -> Result<String, String> {
    let secs = seconds.unwrap_or(45).clamp(5, 300);
    let threads = threads.unwrap_or(3).clamp(1, 8);
    let id = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let wv = app.get_webview(&tab_label(id)).ok_or_else(|| format!("tab {} has no webview", id))?;
    let js = r#"(function (secs, n) {
        function report(m) { try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[PROBE-CPU] ' + m }); } catch (e) {} }
        try {
            if (window.__qbProbeCpuStop) window.__qbProbeCpuStop();
            var stopped = false, workers = [], timer = null;
            function stop() {
                if (stopped) return;
                stopped = true;
                workers.forEach(function (w) { try { w.terminate(); } catch (e) {} });
                if (timer) clearTimeout(timer);
                window.__qbProbeCpuStop = null;
                report('stopped');
            }
            window.__qbProbeCpuStop = stop;
            try {
                var url = URL.createObjectURL(new Blob(['for(;;){}'], { type: 'text/javascript' }));
                for (var i = 0; i < n; i++) workers.push(new Worker(url));
                report('started ' + workers.length + ' worker(s)');
            } catch (e) {
                report('workers blocked (' + e + '), using single-thread fallback; will not reach 120%');
                (function slice() { if (stopped) return; var t = performance.now(); while (performance.now() - t < 90) {} setTimeout(slice, 10); })();
            }
            timer = setTimeout(stop, secs * 1000);
        } catch (e) { report('failed: ' + e); }
    })(__SECS__, __N__);"#
        .replace("__SECS__", &secs.to_string())
        .replace("__N__", &threads.to_string());
    wv.eval(&js).map_err(|e| e.to_string())?;
    eprintln!(">>> QUARK_PROBE[cpu]: burning {} thread(s) in tab {} for {}s (expect 'using a lot of resources' after ~25s)", threads, id, secs);
    probe_watch(app, id, secs, "cpu");
    Ok(format!("tab {} burning {} thread(s) for {}s", id, threads, secs))
}

#[tauri::command]
async fn probe_tab_stop(app: tauri::AppHandle) -> Result<(), String> {
    let id = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.eval("window.__qbProbeCpuStop && window.__qbProbeCpuStop();").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn trigger_error_screen(app: tauri::AppHandle, state: State<'_, TabState>) {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        let wanted_blank = BLANK_TABS.lock().unwrap().contains(&active);
        if wanted_blank {
            if wv.url().map(|u| u.as_str() == "about:blank").unwrap_or(false) {
                return;
            }
            BLANK_TABS.lock().unwrap().retain(|x| *x != active);
        }
        redirect_to_error_page(&app, &wv);
    }
}

#[tauri::command]
fn get_tabs(app: tauri::AppHandle, webview: tauri::Webview, state: State<TabState>) -> (Vec<Tab>, u32) {
    let w = win_of_label(webview.label());
    (
        state.tabs.lock().unwrap().iter().filter(|t| t.win == w).cloned().collect(),
        active_of(&app, w),
    )
}


#[cfg(not(webkit))]
#[tauri::command]
fn grab_chrome_pointer(_app: tauri::AppHandle) -> Result<(), String> {
    Ok(())
}


#[cfg(not(webkit))]
#[tauri::command]
fn ungrab_chrome_pointer(_app: tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
async fn set_chrome_click_regions(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    regions: Vec<(f64, f64, f64, f64)>,
) -> Result<(), String> {
    if let Some(wv) = chrome_wv(&app) {

        if std::env::var("QB_NO_RAISE").is_ok() {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, 100000.0, 100000.0)]);
        } else {
            set_gtk_input_shape(&wv, &regions);
        }

        let unchanged = {
            let last = state.last_click_regions.lock().unwrap();
            last.as_ref() == Some(&regions)
        };

        if !unchanged {
            raise_gtk_widget(&wv);
            let active_id = *state.active.lock().unwrap();
            restack_above(&app, &wv, &tab_label(active_id));
            *state.last_click_regions.lock().unwrap() = Some(regions);
        }
    } else {
        eprintln!("[set_chrome_click_regions] app.get_webview(\"chrome\") returned None - cannot raise");
    }
    Ok(())
}

#[tauri::command]
async fn stop_loading(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        #[cfg(webkit)]
        {
            let _ = wv.with_webview(|w| {
                use webkit2gtk::WebViewExt;
                w.inner().stop_loading();
            });
        }
        #[cfg(not(webkit))]
        {
            let _ = wv.eval("window.stop();");
        }
        {
            let mut b = BLANK_TABS.lock().unwrap();
            b.retain(|x| *x != active);
            b.push(active);
        }
    }
    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
        tab.loading = false;
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("window.__qbResetLoadProgress && window.__qbResetLoadProgress(); if (window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

#[tauri::command]
async fn reload_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();

    if tab_looks_hung(&app, active) {
        if let Some(wv) = app.get_webview(&tab_label(active)) {
            if let Some(u) = live_external_url(&wv) {
                if let Some(t) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
                    t.url = u;
                }
            }
        }
        restart_hung_tab(&app, active);
        return Ok(());
    }

    wake_tab_if_frozen(&app, &state, active);
    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
        tab.loading = true;
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        #[cfg(webkit)]
        {
            let _ = wv.with_webview(|webview| {
                use webkit2gtk::WebViewExt;
                webview.inner().reload();
            });
        }
        #[cfg(not(webkit))]
        {
            wv.eval("location.reload();").ok();
        }
    }
    Ok(())
}

#[tauri::command]
async fn hard_reload_tab(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<(), String> {
    let (url, was_active) = {
        let tabs = state.tabs.lock().unwrap();
        let active = *state.active.lock().unwrap();
        match tabs.iter().find(|t| t.id == id) {
            Some(t) => (t.url.clone(), t.id == active),
            None => return Ok(()),
        }
    };

    let old_pid = state.tabs.lock().unwrap().iter().find(|t| t.id == id).and_then(|t| t.pid);

    if let Some(pid) = old_pid {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            let _ = wv.hide();
        }
        if kill_renderer_for_tab(&app, id, pid, "rebuild") {
            for _ in 0..20 {
                if !std::path::Path::new(&format!("/proc/{}", pid)).exists() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    }

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        forget_snap_observer(id);
        match wv.close() {
            Ok(()) => {}
            Err(e) => {
                eprintln!("[QUARK] wv.close() failed for hard_reload_tab {}: {} - forcing raw GTK destroy instead", id, e);
                force_destroy_gtk_widget(&wv);
            }
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    clear_tab_audio(&app, &state, id);

    if let Some(t) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
        t.loading = true;
        t.pid = None;
        t.frozen = false;
    }
    clear_tab_hung(id);
    watch_old_renderer(&app, id, old_pid);

    if let Some(window) = cur_window(&app) {
        create_child_webview(&window, id, &url, was_active)?;
    }

    let zoom = state.tabs.lock().unwrap().iter().find(|t| t.id == id).map(|t| t.zoom).unwrap_or(1.0);
    apply_and_push_zoom(&app, id, zoom);

    if let Some(health) = app.try_state::<TabHealthState>() {
        health.warned.lock().unwrap().remove(&id);
        health.mem_warned.lock().unwrap().remove(&id);
        health.hot_ticks.lock().unwrap().remove(&id);
        health.last_heartbeat.lock().unwrap().insert(id, std::time::Instant::now());
    }

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("if(window.__qbSetTabFrozen) window.__qbSetTabFrozen({}, false);", id)).ok();
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    let was_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    if was_minimized {
        relayout_minimized_bubbles(&app);
    }

    Ok(())
}

#[tauri::command]
async fn new_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    url: Option<String>,
) -> Result<(), String> {
    let r = new_tab_inner(app.clone(), state, url).await;
    // A new active tab outside the split must take the whole window: hide the split panes.
    split_enforce(&app);
    r
}

async fn new_tab_inner(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    url: Option<String>,
) -> Result<(), String> {
    static NEW_TAB_GATE: std::sync::OnceLock<tauri::async_runtime::Mutex<()>> = std::sync::OnceLock::new();
    let _gate = NEW_TAB_GATE.get_or_init(|| tauri::async_runtime::Mutex::new(())).lock().await;

    schedule_session_save(&app);
    let is_blank_tab = url.is_none();
    let target = url.unwrap_or_else(|| DEFAULT_URL.to_string());
    let old_active = *state.active.lock().unwrap();
    let id = {
        let mut next_id = state.next_id.lock().unwrap();
        let id = *next_id;
        *next_id += 1;
        id
    };

    state.tabs.lock().unwrap().push(Tab { win: cur_win(),
        id,
        title: "New Tab".into(),
        url: target.clone(),
        pid: None,
        muted: false,
        audio_playing: false,
        pinned: false,
        zoom: 1.0,
        nav_stack: vec![target.clone()],
        nav_index: 0,
        suppress_push: false, suspended: false, frozen: false,
        loading: true,
    });

    close_tab_context_menu(&app, old_active);

    *state.active.lock().unwrap() = id;
    sync_devtools_visibility(&app);

    {
        let app_w = app.clone();
        tauri::async_runtime::spawn(async move {
            let before_all: Vec<(u32, u32, String, bool)> = app_w.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
                .iter().filter_map(|t| t.pid.map(|p| (t.id, p, t.url.chars().take(60).collect::<String>(), t.suspended))).collect();
            let mut before: Vec<(u32, u32)> = Vec::new();
            for (tid, pid, url, susp) in &before_all {
                if std::path::Path::new(&format!("/proc/{}", pid)).exists() {
                    before.push((*tid, *pid));
                } else {
                    eprintln!(">>> QUARK_NEWTAB_WATCH: opening tab {} - tab {} ({}, suspended={}) already had a dead renderer pid {} BEFORE the open (stale record or earlier crash)",
                        id, tid, url, susp, pid);
                }
            }
            let mut reported = std::collections::HashSet::new();
            for step in 1..=14u64 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if step == 2 || step == 6 {
                    let stale: Vec<(String, tauri::Webview)> = {
                        let st = app_w.state::<TabState>();
                        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
                        app_w.webviews().into_iter()
                            .filter(|(label, _)| label.starts_with("tab-"))
                            .filter(|(label, _)| {
                                let tid = label.trim_start_matches("tab-").parse::<u32>().ok();
                                match tid.and_then(|i| tabs.iter().find(|t| t.id == i)) {
                                    Some(t) => t.suspended,
                                    None => true,
                                }
                            })
                            .collect()
                    };
                    for (label, wv) in stale {
                        eprintln!(">>> QUARK_STALE_WEBVIEW: {} has no live tab behind it - closing it", label);
                        let _ = wv.close();
                    }
                }
                for (tid, pid) in &before {
                    if reported.contains(tid) { continue; }
                    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok();
                    let state_ch = stat.as_ref().and_then(|s| s.rfind(')').and_then(|i| s[i + 1..].trim_start().chars().next()));
                    if stat.is_none() || state_ch == Some('Z') || state_ch == Some('T') {
                        reported.insert(*tid);
                        eprintln!(">>> QUARK_NEWTAB_WATCH: opening tab {} - tab {} renderer pid {} is {} ({}ms after open)",
                            id, tid, pid,
                            if stat.is_none() { "GONE".to_string() } else { format!("state {:?}", state_ch) },
                            step * 300);
                    }
                }
            }
        });
    }

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    if let Some(window) = cur_window(&app) {
        create_child_webview(&window, id, &target, true)?;
    }

    if let Some(wv) = app.get_webview(&tab_label(old_active)) {
        wv.hide().map_err(|e| e.to_string())?;
    }
    apply_bubble_scope(&app);

    if let Some(chrome_wv) = chrome_wv(&app) {

        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();

        chrome_wv.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, 1.0);", id)).ok();
    }

    if is_blank_tab {
        let app_refocus = app.clone();
        tauri::async_runtime::spawn(async move {
            for ms in [0u64, 120, 350, 800] {
                if ms > 0 { tokio::time::sleep(std::time::Duration::from_millis(ms)).await; }
                let still_active = {
                    let st = app_refocus.state::<TabState>();
                    let a = *st.active.lock().unwrap();
                    a == id
                };
                if !still_active { return; }
                let app_main = app_refocus.clone();
                let _ = app_refocus.run_on_main_thread(move || {
                    if let Some(wv) = app_main.get_webview(&tab_label(id)) {
                        let _ = wv.set_focus();
                        let _ = wv.eval("(function(){var a=document.activeElement;if(a&&(a.tagName==='INPUT'||a.tagName==='TEXTAREA'))return;var i=document.getElementById('search-input')||document.querySelector('input[type=search],input[type=text]');if(i)i.focus();})();");
                    }
                });
            }
        });
    }

    Ok(())
}

#[tauri::command]
async fn duplicate_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    eprintln!("[duplicate_tab] invoked for id={}", id);
    let old_active = *state.active.lock().unwrap();

    let (source_url, insert_at) = {
        let tabs = state.tabs.lock().unwrap();
        match tabs.iter().position(|t| t.id == id) {
            Some(idx) => (tabs[idx].url.clone(), idx + 1),
            None => {
                eprintln!("[duplicate_tab] id={} not found in tabs list - nothing to duplicate", id);
                return Ok(());
            }
        }
    };

    let new_id = {
        let mut next_id = state.next_id.lock().unwrap();
        let new_id = *next_id;
        *next_id += 1;
        new_id
    };

    {
        let mut tabs = state.tabs.lock().unwrap();
        let insert_at = insert_at.min(tabs.len());
        tabs.insert(insert_at, Tab { win: cur_win(),
            id: new_id,
            title: "New Tab".into(),
            url: source_url.clone(),
            pid: None,
            muted: false,
            audio_playing: false,
            pinned: false,
            zoom: 1.0,
            nav_stack: vec![source_url.clone()],
            nav_index: 0,
            suppress_push: false,
            suspended: false, frozen: false,
            loading: true,
        });
    }

    close_tab_context_menu(&app, old_active);
    if let Some(wv) = app.get_webview(&tab_label(old_active)) {
        wv.hide().map_err(|e| e.to_string())?;
    }

    *state.active.lock().unwrap() = new_id;
    apply_bubble_scope(&app);
    sync_devtools_visibility(&app);

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    if let Some(window) = cur_window(&app) {
        create_child_webview(&window, new_id, &source_url, true)?;
    }

    if let Some(chrome_wv) = chrome_wv(&app) {
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
        chrome_wv.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, 1.0);", new_id)).ok();
    }

    Ok(())
}

#[tauri::command]
fn request_duplicate_tab(app: tauri::AppHandle, id: u32) -> Result<(), String> {
    eprintln!("[request_duplicate_tab] invoked for id={}", id);
    match chrome_wv(&app) {
        Some(chrome_wv) => {
            let script = format!("window.__qbShortcut && window.__qbShortcut('duplicateTab:{}');", id);
            match chrome_wv.eval(&script) {
                Ok(()) => eprintln!("[request_duplicate_tab] eval dispatched into chrome for id={}", id),
                Err(e) => eprintln!("[request_duplicate_tab] eval into chrome FAILED for id={}: {}", id, e),
            }
        }
        None => eprintln!("[request_duplicate_tab] chrome webview not found (app.get_webview(\"chrome\") returned None)"),
    }
    Ok(())
}

#[tauri::command]
async fn suspend_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    suspend_tab_force(app, state, id, false).await
}

async fn suspend_tab_force(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    force: bool,
) -> Result<(), String> {
    let active_id = *state.active.lock().unwrap();
    if id == active_id {
        return Ok(());
    }

    let is_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    if is_minimized && !force {
        return Ok(());
    }

    let (already_suspended, skip) = {
        let tabs = state.tabs.lock().unwrap();
        match tabs.iter().find(|t| t.id == id) {
            Some(t) => (t.suspended, t.pinned || t.audio_playing),
            None => return Ok(()),
        }
    };
    if already_suspended || (skip && !force) {
        return Ok(());
    }

    woken_loading().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    hard_unfreeze_tab(&app, id, "before suspend (closing its webview)");
    let old_pid = state.tabs.lock().unwrap().iter().find(|t| t.id == id).and_then(|t| t.pid);
        let had_wv = if let Some(wv) = app.get_webview(&tab_label(id)) {
        let _ = wv.eval(&format!("{} window.__qbDiscardSave && window.__qbDiscardSave();", QB_SCROLL_REPORT_JS));
        true
    } else { false };
    if had_wv {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    }
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        eprintln!("[QUARK] suspend_tab {}: webview found, closing", id);
        forget_snap_observer(id);
        match wv.close() {
            Ok(()) => {}
            Err(e) => {
                eprintln!("[QUARK] wv.close() failed for suspended tab {}: {} - forcing raw GTK destroy instead", id, e);
                force_destroy_gtk_widget(&wv);
            }
        }
    } else {
        eprintln!("[QUARK] suspend_tab {}: app.get_webview() returned None - nothing to close (already gone?)", id);
    }

    {
        let mut tabs = state.tabs.lock().unwrap();
        if let Some(t) = tabs.iter_mut().find(|t| t.id == id) {
            t.suspended = true;
            t.pid = None;
        }
    }
    watch_old_renderer(&app, id, old_pid);

    clear_tab_audio(&app, &state, id);

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    Ok(())
}

#[tauri::command]
async fn freeze_tab(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<(), String> {
    let is_mini = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id)).unwrap_or(false);
    if is_mini { return Ok(()); }
    let should_freeze = {
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter_mut().find(|t| t.id == id) {
            Some(t) if !t.frozen && !t.suspended => {
                t.frozen = true;
                true
            }
            _ => return Ok(()),
        }
    };
    if !should_freeze {
        return Ok(());
    }

    let active = *state.active.lock().unwrap();
    if let Some(active_wv) = app.get_webview(&tab_label(active)) {
        if let Err(e) = active_wv.eval(
            "if (window.__qbFreezeAlert) { \
                window.__qbFreezeAlert(); \
            } else if (window.__qbToast) { \
                window.__qbToast('Tab frozen - click it to resume', 'info'); \
            } else if (window.flashShortcutToast) { \
                window.flashShortcutToast('Tab frozen - click it to resume'); \
            }"
        ) {
            eprintln!(">>> QUARK_FREEZE_TOAST eval error: {}", e);
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
    }

    soft_freeze_tab(&app, id);
    if let Some(health) = app.try_state::<TabHealthState>() {
        health.warned.lock().unwrap().remove(&id);
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("if(window.__qbSetTabFrozen) window.__qbSetTabFrozen({}, true);", id)).ok();
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

#[tauri::command]
fn unfreeze_tab(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<(), String> {
    wake_tab_if_frozen(&app, &state, id);
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

#[tauri::command]
fn unfreeze_active_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    wake_tab_if_frozen(&app, &state, active);
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

#[tauri::command]
async fn close_active_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    eprintln!("[QB_CLOSE_DEBUG] close_active_tab called, resolved active={}", active);
    let result = close_tab(app, state, active).await;
    eprintln!("[QB_CLOSE_DEBUG] close_active_tab -> close_tab({}) returned {:?}", active, result);
    result
}

#[tauri::command]
fn tab_heartbeat(app: tauri::AppHandle, webview: tauri::Webview) {
    let label = webview.label();
    if let Some(id_str) = label.strip_prefix("tab-") {
        if let Ok(id) = id_str.parse::<u32>() {
            clear_tab_hung(id);
            if let Some(health) = app.try_state::<TabHealthState>() {
                health.last_heartbeat.lock().unwrap().insert(id, std::time::Instant::now());
            }
        }
    }
}

#[tauri::command]
async fn switch_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    let old_active = *state.active.lock().unwrap();
    if old_active == id {
        wake_tab_if_frozen(&app, &state, id);
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
        }
        split_enforce(&app);
        return Ok(());
    }

    let exists = state.tabs.lock().unwrap().iter().any(|t| t.id == id);
    if !exists { return Ok(()); }

    wake_tab_if_suspended(&app, &state, id)?;
    wake_tab_if_frozen(&app, &state, id);
    if let Some(p) = split_partner(id) {
        let _ = wake_tab_if_suspended(&app, &state, p);
        wake_tab_if_frozen(&app, &state, p);
    }

    if let Some(health) = app.try_state::<TabHealthState>() {
        health.warned.lock().unwrap().remove(&id);
    }

    {
        let still_loading_woken = woken_loading().lock().unwrap_or_else(|e| e.into_inner()).contains(&old_active);
        let (loading, keep_going) = {
            let tabs = state.tabs.lock().unwrap();
            tabs.iter().find(|t| t.id == old_active)
                .map(|t| (t.loading, t.pinned || t.audio_playing))
                .unwrap_or((false, true))
        };
        let is_mini = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap().contains(&old_active)).unwrap_or(false);
        if still_loading_woken && loading && !keep_going && !is_mini {
            stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).insert(old_active);
            woken_loading().lock().unwrap_or_else(|e| e.into_inner()).remove(&old_active);
            stop_tab_load(&app, old_active);
            eprintln!(">>> QUARK_LOAD: stopped load of tab {} (switched away while loading)", old_active);
        }
    }

    close_tab_context_menu(&app, old_active);

    if let Some(window) = cur_window(&app) {
        if let Ok(size) = window.inner_size() {
            let hidden = app.try_state::<ChromeVisibility>()
                .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
                .unwrap_or(false);
            layout_single_tab(&app, id, size, hidden);
            if let Some(p) = split_partner(id) {
                layout_single_tab(&app, p, size, hidden);
            }
        }
    }

    if let Some(p) = split_partner(id) {
        if let Some(pw) = app.get_webview(&tab_label(p)) { let _ = pw.show(); }
    }
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.show().map_err(|e| e.to_string())?;
        wv.set_focus().map_err(|e| e.to_string())?;
        let was_cut_short = stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        if was_cut_short {
            #[cfg(webkit)]
            {
                let _ = wv.with_webview(|w| {
                    use webkit2gtk::WebViewExt;
                    w.inner().reload();
                });
            }
            #[cfg(not(webkit))]
            {
                let _ = wv.eval("location.reload();");
            }
            if let Some(t) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
                t.loading = true;
            }
            woken_loading().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
            eprintln!(">>> QUARK_LOAD: resuming load of tab {} (switched back to a cut-short tab)", id);
        }
    }
    // In a split, the previously active pane stays on screen when the new tab is its partner.
    if split_partner(id) != Some(old_active) {
        if let Some(old_wv) = app.get_webview(&tab_label(old_active)) {
            old_wv.hide().ok();
        }
    }
    nudge_tab_repaint(&app, id);
    // Publish the new active tab now, so the chrome refresh below (and any get_tabs) sees it immediately.
    *state.active.lock().unwrap() = id;
    split_enforce(&app);

    if let Some(chrome_wv) = chrome_wv(&app) {

        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    let new_zoom = state.tabs.lock().unwrap().iter().find(|t| t.id == id).map(|t| t.zoom);
    if let Some(zoom) = new_zoom {
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, {});", id, zoom)).ok();
        }
    }

    // Everything that doesn't affect what's on screen runs off the critical path, and is skipped if a newer switch already happened.
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let st = app2.state::<TabState>();
        if *st.active.lock().unwrap() != id { return; }
        schedule_session_save(&app2);
        apply_bubble_scope(&app2);
        push_bubble_overlay(&app2);
        sync_devtools_visibility(&app2);
    });
    Ok(())
}

// ───────────── Split view commands ─────────────

const SPLIT_DIAG_JS: &str = r#"(function(){var n=0,t0=performance.now();function f(){n++;if(performance.now()-t0<1000)requestAnimationFrame(f);}requestAnimationFrame(f);setTimeout(function(){var real='?';try{real=Object.getOwnPropertyDescriptor(Document.prototype,'visibilityState').get.call(document);}catch(e){}try{window.__TAURI__.core.invoke('log_chrome_js_error',{message:'QB_SPLITDIAG host='+location.hostname+' real_visibility='+real+' hasFocus='+document.hasFocus()+' raf_frames='+n}).catch(function(){});}catch(e){}},1300);})();"#;

fn split_diag(app: &tauri::AppHandle) {
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        if let Some(s) = split_active(&app2) {
            for pane in [s.first, s.second] {
                qb_eval_on_main(&app2, &tab_label(pane), SPLIT_DIAG_JS.to_string());
            }
        }
    });
}

#[tauri::command]
async fn split_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let r = split_tab_inner(app, state, id, x, y).await;
    if let Err(e) = &r { eprintln!(">>> QUARK_SPLIT: split_tab failed: {}", e); }
    r
}

async fn split_tab_inner(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    x: f64,
    y: f64,
) -> Result<(), String> {
    qb_split_hint(&app, None);
    eprintln!(">>> QUARK_SPLIT: split_tab id={} at ({:.0},{:.0})", id, x, y);
    if !(x.is_finite() && y.is_finite()) { return Err("bad position".into()); }
    let active = *state.active.lock().unwrap();
    let win = tab_win(&app, id);
    let minimized_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().clone())
        .unwrap_or_default();
    if minimized_ids.contains(&id) { return Err("restore the minimized tab before splitting".into()); }
    let other = if let Some(p) = split_partner(id) {
        p
    } else if id == active {
        let tabs = state.tabs.lock().unwrap();
        let strip: Vec<u32> = tabs.iter()
            .filter(|t| t.win == win && !minimized_ids.contains(&t.id) && (t.id == id || split_of(t.id).is_none()))
            .map(|t| t.id).collect();
        let pos = strip.iter().position(|&t| t == id).ok_or("no such tab")?;
        strip.get(pos + 1).or_else(|| pos.checked_sub(1).and_then(|p| strip.get(p))).copied()
            .ok_or("need at least two tabs to split")?
    } else {
        if !state.tabs.lock().unwrap().iter().any(|t| t.id == id) { return Err("no such tab".into()); }
        if tab_win(&app, active) != win { return Err("tab is in another window".into()); }
        if minimized_ids.contains(&active) { return Err("restore minimized tabs before splitting".into()); }
        active
    };
    let sid = split_of(id);
    let so = split_of(other);
    if (sid.is_some() || so.is_some()) && sid != so {
        return Err("that tab is already in another split - close that split first".into());
    }
    let content = full_tab_rect(&app).ok_or("no window")?;
    let zone = split_zone_at(content, x, y);

    wake_tab_if_suspended(&app, &state, id)?;
    wake_tab_if_frozen(&app, &state, id);
    wake_tab_if_suspended(&app, &state, other)?;
    wake_tab_if_frozen(&app, &state, other);

    split_clear(&app, id);

    let vertical = zone == "top" || zone == "bottom";
    let dragged_first = zone == "left" || zone == "top";
    let (first, second) = if dragged_first { (id, other) } else { (other, id) };
    split_store(SplitInfo { first, second, vertical, ratio: 0.5, win });

    {
        let mut tabs = state.tabs.lock().unwrap();
        let fp = tabs.iter().position(|t| t.id == first);
        let sp = tabs.iter().position(|t| t.id == second);
        if let (Some(fp), Some(sp)) = (fp, sp) {
            if tabs[fp].pinned == tabs[sp].pinned && sp != fp + 1 {
                let moved = tabs.remove(sp);
                let at = if sp < fp { fp } else { fp + 1 };
                tabs.insert(at, moved);
            }
        }
    }
    schedule_session_save(&app);
    switch_tab(app.clone(), state, id).await?;
    split_enforce(&app);
    if let Some(c) = chrome_wv(&app) {
        c.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();").ok();
    }
    split_diag(&app);
    eprintln!(">>> QUARK_SPLIT: split active zone={} first={} second={} vertical={}", zone, first, second, vertical);
    Ok(())
}

#[tauri::command]
async fn split_tab_menu(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    zone: String,
) -> Result<(), String> {
    let (cx, cy, cw, ch) = full_tab_rect(&app).ok_or("no window")?;
    let (x, y) = match zone.as_str() {
        "left" => (cx + 1.0, cy + ch / 2.0),
        "right" => (cx + cw - 1.0, cy + ch / 2.0),
        "top" => (cx + cw / 2.0, cy + 1.0),
        "bottom" => (cx + cw / 2.0, cy + ch - 1.0),
        _ => return Err("bad zone".into()),
    };
    let r = split_tab_inner(app, state, id, x, y).await;
    if let Err(e) = &r { eprintln!(">>> QUARK_SPLIT: split_tab_menu failed: {}", e); }
    r
}

fn qb_split_hint(app: &tauri::AppHandle, zone: Option<&str>) {
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let js = match zone {
        Some(z) => format!("window.__qbSplitHint && window.__qbSplitHint('{}');", z),
        None => "window.__qbSplitHint && window.__qbSplitHint(null);".to_string(),
    };
    qb_eval_on_main(app, &tab_label(active), js);
}

#[tauri::command]
fn split_drag_hint(app: tauri::AppHandle, x: f64, y: f64, show: bool) {
    if !show || !(x.is_finite() && y.is_finite()) {
        qb_split_hint(&app, None);
        return;
    }
    match full_tab_rect(&app) {
        Some(c) => {
            let zone = split_zone_at(c, x, y);
            qb_split_hint(&app, Some(zone));
        }
        None => qb_split_hint(&app, None),
    }
}

struct SplitDragState {
    anchor: (f64, f64),
    start_ratio: f64,
}

static SPLIT_DRAG: std::sync::Mutex<Option<SplitDragState>> = std::sync::Mutex::new(None);
static SPLIT_DRAG_GEN: AtomicU64 = AtomicU64::new(0);

fn split_drag_ratio(s: &SplitInfo, c: (f64, f64, f64, f64), start: f64, delta: f64) -> f64 {
    let usable = ((if s.vertical { c.3 } else { c.2 }) - SPLIT_GAP).max(1.0);
    (start + delta / usable).clamp(SPLIT_MIN_RATIO, 1.0 - SPLIT_MIN_RATIO)
}

fn split_drag_now(app: &tauri::AppHandle) -> Option<(SplitInfo, f64)> {
    let s = split_active(app)?;
    let (cx, cy) = cursor_window_xy(app)?;
    let c = full_tab_rect(app)?;
    let st = SPLIT_DRAG.lock().unwrap_or_else(|e| e.into_inner());
    let d = st.as_ref()?;
    let delta = if s.vertical { cy - d.anchor.1 } else { cx - d.anchor.0 };
    Some((s, split_drag_ratio(&s, c, d.start_ratio, delta)))
}

fn split_drag_arm(app: &tauri::AppHandle, on: bool) {
    let js = format!("window.__qbSplitDragState && window.__qbSplitDragState({});", on);
    if let Some(s) = split_active(app) {
        for pane in [s.first, s.second] {
            qb_eval_on_main(app, &tab_label(pane), js.clone());
        }
    }
}

fn split_drag_tick(app: &tauri::AppHandle) {
    if let Some((s, r)) = split_drag_now(app) {
        split_ghost(app, &s, Some(r));
    }
}

fn split_drag_commit(app: &tauri::AppHandle) {
    SPLIT_DRAG_GEN.fetch_add(1, Ordering::SeqCst);
    let result = split_drag_now(app);
    let had_drag = SPLIT_DRAG.lock().unwrap_or_else(|e| e.into_inner()).take().is_some();
    if !had_drag { return; }
    split_drag_arm(app, false);
    let Some((mut s, new_ratio)) = result else {
        if let Some(a) = split_active(app) { split_ghost(app, &a, None); }
        return;
    };
    split_ghost(app, &s, None);
    let first_grows = new_ratio > s.ratio;
    eprintln!(">>> QUARK_SPLIT: drag commit ratio {:.3} -> {:.3}", s.ratio, new_ratio);
    s.ratio = new_ratio;
    split_store(s);
    schedule_session_save(app);
    split_relayout_panes(app, first_grows);
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let app3 = app2.clone();
        let _ = app2.run_on_main_thread(move || split_relayout_panes(&app3, true));
    });
}

fn split_ghost(app: &tauri::AppHandle, s: &SplitInfo, ratio: Option<f64>) {
    let content = full_tab_rect(app);
    for pane in [s.first, s.second] {
        let js = match (ratio, content) {
            (Some(r), Some(c)) => {
                let pr = split_pane_rect(s, pane, c);
                let (origin, extent, total, start) = if s.vertical { (pr.1, pr.3, c.3, c.1) } else { (pr.0, pr.2, c.2, c.0) };
                let center = start + ((total - SPLIT_GAP).max(0.0) * r).round() + SPLIT_GAP / 2.0;
                let local = center - origin;
                if local < -SPLIT_GAP || local > extent + SPLIT_GAP {
                    "window.__qbSplitGhost && window.__qbSplitGhost(null);".to_string()
                } else {
                    let z = tab_page_zoom(app, pane);
                    format!("window.__qbSplitGhost && window.__qbSplitGhost({});", local.clamp(0.0, extent) / z)
                }
            }
            _ => "window.__qbSplitGhost && window.__qbSplitGhost(null);".to_string(),
        };
        qb_eval_on_main(app, &tab_label(pane), js);
    }
}

#[tauri::command]
fn split_drag(app: tauri::AppHandle, delta: f64, begin: bool, end: Option<bool>) {
    let _ = delta;
    if end.unwrap_or(false) {
        split_drag_commit(&app);
        return;
    }
    if !begin { return; }
    let Some(s) = split_active(&app) else {
        eprintln!(">>> QUARK_SPLIT: drag begin with no active split");
        return;
    };
    let Some(anchor) = cursor_window_xy(&app) else {
        eprintln!(">>> QUARK_SPLIT: drag begin could not read the cursor position");
        return;
    };
    *SPLIT_DRAG.lock().unwrap_or_else(|e| e.into_inner()) = Some(SplitDragState { anchor, start_ratio: s.ratio });
    eprintln!(">>> QUARK_SPLIT: drag begin ratio={:.3} anchor=({:.0},{:.0})", s.ratio, anchor.0, anchor.1);
    split_drag_arm(&app, true);
    let gen = SPLIT_DRAG_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let started = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(16)).await;
            if SPLIT_DRAG_GEN.load(Ordering::SeqCst) != gen { return; }
            if started.elapsed() > std::time::Duration::from_secs(60) { break; }
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || {
                if SPLIT_DRAG_GEN.load(Ordering::SeqCst) == gen { split_drag_tick(&app3); }
            });
        }
        let app3 = app2.clone();
        let _ = app2.run_on_main_thread(move || {
            if SPLIT_DRAG_GEN.load(Ordering::SeqCst) == gen { split_drag_commit(&app3); }
        });
    });
}

#[tauri::command]
fn split_drag_end(app: tauri::AppHandle, delta: f64) {
    let _ = delta;
    split_drag_commit(&app);
}

#[tauri::command]
fn split_set_ratio(app: tauri::AppHandle, ratio: f64) {
    if !ratio.is_finite() { return; }
    let Some(mut s) = split_active(&app) else { return; };
    s.ratio = ratio.clamp(SPLIT_MIN_RATIO, 1.0 - SPLIT_MIN_RATIO);
    split_store(s);
    schedule_session_save(&app);
    split_relayout(&app);
}

#[tauri::command]
fn split_close(app: tauri::AppHandle) {
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    split_clear(&app, active);
}

#[tauri::command]
fn split_close_tab(app: tauri::AppHandle, id: u32) {
    split_clear(&app, id);
}

#[tauri::command]
fn split_info(webview: tauri::Webview, state: State<TabState>) -> Option<serde_json::Value> {
    let id = webview.label().strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok())?;
    let s = split_of(id)?;
    let active = *state.active.lock().unwrap();
    Some(serde_json::json!({
        "role": if s.first == id { "first" } else { "second" },
        "vertical": s.vertical,
        "active": active == id,
    }))
}

#[tauri::command]
async fn split_wake(app: tauri::AppHandle, webview: tauri::Webview, attempt: u32) {
    let Some(id) = webview.label().strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) else { return };
    let shown = |app: &tauri::AppHandle| split_active(app).map(|s| s.first == id || s.second == id).unwrap_or(false);
    if !shown(&app) { return; }
    eprintln!(">>> QUARK_SPLITWAKE: pane {} reports hidden, attempt {}", id, attempt);
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if !split_active(&app2).map(|s| s.first == id || s.second == id).unwrap_or(false) { return; }
        let Some(wv) = app2.get_webview(&tab_label(id)) else { return };
        match attempt {
            0 | 1 => qb_cef_unhide(&wv),
            2 | 3 => {
                let _ = wv.hide();
                let _ = wv.show();
            }
            _ => {
                let _ = wv.hide();
                let _ = wv.show();
                split_relayout_panes(&app2, true);
                let _ = wv.set_focus();
            }
        }
    });
}

#[tauri::command]
async fn split_focus(app: tauri::AppHandle, webview: tauri::Webview, state: State<'_, TabState>) -> Result<(), String> {
    let Some(id) = webview.label().strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) else { return Ok(()); };
    if split_partner(id).is_none() { return Ok(()); }
    if *state.active.lock().unwrap() == id { return Ok(()); }
    let app2 = app.clone();
    let r = switch_tab(app, state, id).await;
    split_diag(&app2);
    r
}

#[tauri::command]
fn squeeze_tab(app: tauri::AppHandle, id: u32, recycle: Option<bool>) {
    if recycle.unwrap_or(false) {
        recycle_now(&app);
        return;
    }
    #[cfg(not(webkit))]
    squeeze_renderer(&app, id);
    #[cfg(webkit)]
    { let _ = (&app, id); }
}

#[tauri::command]
async fn minimize_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    minimized: State<'_, MinimizedTabs>,
    id: u32,
) -> Result<(), String> {
    let exists = state.tabs.lock().unwrap().iter().any(|t| t.id == id);
    if !exists { return Ok(()); }
    // Remember the split before it is cleared: the tab's pane size is where its minimize animation must start from,
    // and its partner is the tab that should take over the window.
    let was_split = split_of(id);
    if was_split.is_some() { split_clear(&app, id); }
    let split_partner_pick = was_split.and_then(|s| {
        let p = if s.first == id { s.second } else { s.first };
        let m = minimized.0.lock().unwrap();
        if m.contains(&p) { None } else { Some(p) }
    });

    {
        let tabs = state.tabs.lock().unwrap();
        let m = minimized.0.lock().unwrap();
        let visible_count = tabs.iter().filter(|t| !m.contains(&t.id)).count();
        if visible_count <= 1 {
            return Ok(());
        }
    }

    {
        let m = minimized.0.lock().unwrap();
        if m.contains(&id) { return Ok(()); }
    }
    wake_tab_if_suspended(&app, &state, id)?;
    {
        let mut m = minimized.0.lock().unwrap();
        if m.contains(&id) { return Ok(()); }
        m.push(id);
    }
    minimized.1.lock().unwrap().remove(&id);

    let old_active = *state.active.lock().unwrap();
    if old_active == id {
        let new_active = {
            let tabs = state.tabs.lock().unwrap();
            let m = minimized.0.lock().unwrap();
            let pos = tabs.iter().position(|t| t.id == id);
            let mut found = None;
            if let Some(pos) = pos {
                for t in tabs.iter().skip(pos + 1) {
                    if !m.contains(&t.id) { found = Some(t.id); break; }
                }
                if found.is_none() {
                    for t in tabs.iter().take(pos).rev() {
                        if !m.contains(&t.id) { found = Some(t.id); break; }
                    }
                }
            }
            // A tab that was in a split hands the window to its partner instead of whichever tab sits next to it.
            split_partner_pick.or(found)
        };

        if let Some(new_active) = new_active {
            let _ = wake_tab_if_suspended(&app, &state, new_active);
            if let Some(window) = cur_window(&app) {
                if let Ok(size) = window.inner_size() {
                    let hidden = app.try_state::<ChromeVisibility>()
                        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
                        .unwrap_or(false);
                    layout_single_tab(&app, new_active, size, hidden);
                }
            }
            if let Some(wv) = app.get_webview(&tab_label(new_active)) {
                wv.show().ok();
                wv.set_focus().ok();
            }
            *state.active.lock().unwrap() = new_active;
            sync_devtools_visibility(&app);
        }
    }

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.show().ok();
    }

    let current_active = *state.active.lock().unwrap();
    apply_bubble_scope(&app);
    if current_active != id {
        if let Some(active_wv) = app.get_webview(&tab_label(current_active)) {
            restack_above(&app, &active_wv, &tab_label(id));
        }
    }

    if let Some(chrome_wv) = chrome_wv(&app) {
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if (window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    let real_zoom = state.tabs.lock().unwrap().iter().find(|t| t.id == id).map(|t| t.zoom).unwrap_or(1.0);
    request_snapshot(&app, id);
    let to_rect = compute_bubble_rects(&app).into_iter()
        .find(|(bid, ..)| *bid == id)
        .map(|(_, x, y, w, h)| (x, y, w, h));
    let from_full = match was_split {
        Some(sp) => full_tab_rect(&app).map(|c| split_pane_rect(&sp, id, c)),
        None => full_tab_rect(&app),
    };
    if let (Some(from_rect), Some(to_rect)) = (from_full, to_rect) {
        animate_webview_bounds(
            app.clone(),
            tab_label(id),
            (from_rect.0, from_rect.1, from_rect.2, from_rect.3, real_zoom),
            (to_rect.0, to_rect.1, to_rect.2, to_rect.3, minimized_bubble_zoom(to_rect.2)),
            move |app| { relayout_minimized_bubbles(app); idle_bubble(app, id); },
        );
    } else {
        relayout_minimized_bubbles(&app);
        idle_bubble(&app, id);
    }
    Ok(())
}

#[tauri::command]
async fn dock_hover(app: tauri::AppHandle, window: tauri::Window, win: Option<u32>) -> bool {
    let Some((from, torn)) = torn_target(&app, &window, win) else { return false };
    if WINDOW_OPS_BUSY.load(Ordering::SeqCst) { return false; }
    let target = strip_window_under_cursor(&app, from);
    let prev = *DOCK_PREVIEW.lock().unwrap();

    match (target, prev) {
        (Some(t), _) => {
            if let (Some(c), Some(dst), Ok(cur)) =
                (chrome_for(&app, t), app.get_window(&win_label(t)), torn.cursor_position())
            {
                if let Ok(p) = dst.inner_position() {
                    let x = (cur.x - p.x as f64) / dst.scale_factor().unwrap_or(1.0);
                    let title = tab_title_for_window(&app, from);
                    let url = tab_url_for_window(&app, from);
                    let _ = c.eval(&format!(
                        "window.__qbPreviewTab && window.__qbPreviewTab({}, {}, {});",
                        serde_json::to_string(&title).unwrap_or("\"\"".into()), x,
                        serde_json::to_string(&url).unwrap_or("\"\"".into())));
                }
            }
            match prev {
                Some((_, old, _, _)) if old == t => {}
                Some((f, old, w, h)) => {
                    clear_preview(&app, old, false);
                    *DOCK_PREVIEW.lock().unwrap() = Some((f, t, w, h));
                }
                None => {
                    let sz = torn.inner_size().unwrap_or(tauri::PhysicalSize::new(900, 600));
                    *DOCK_PREVIEW.lock().unwrap() = Some((from, t, sz.width, sz.height));
                    let _ = torn.set_size(tauri::PhysicalSize::new(1u32, 1u32));
                }
            }
            true
        }
        (None, Some((_, old, w, h))) => {
            eprintln!(">>> DOCK left strip: cursor={:?}", torn.cursor_position().ok());
            for (lbl, w2) in app.windows() {
                if lbl == win_label(from) { continue; }
                eprintln!(">>> DOCK   {} pos={:?} size={:?} scale={:?}", lbl, w2.inner_position().ok(), w2.inner_size().ok(), w2.scale_factor().ok());
            }
            clear_preview(&app, old, false);
            *DOCK_PREVIEW.lock().unwrap() = None;
            let size = tauri::PhysicalSize::new(w, h);
            let _ = torn.set_size(size);
            resize_torn_window(&app, from, size);
            repaint_nudge_torn(&app, from, size);
            false
        }
        (None, None) => false,
    }
}

#[tauri::command]
async fn dock_commit(app: tauri::AppHandle, window: tauri::Window, win: Option<u32>) {
    let Some((from, torn)) = torn_target(&app, &window, win) else { return };
    let pending = DOCK_PREVIEW.lock().unwrap().take();
    if let Some((f, t, w, h)) = pending {
        if f != from { return; }
        let docked = if WINDOW_OPS_BUSY.load(Ordering::SeqCst) {
            false
        } else {
            if let (Some(ch), Some(dst), Ok(cur)) = (chrome_for(&app, t), app.get_window(&win_label(t)), torn.cursor_position()) {
                if let Ok(p) = dst.inner_position() {
                    let hx = (cur.x - p.x as f64) / dst.scale_factor().unwrap_or(1.0);
                    let _ = ch.eval(&format!("window.__qbDockHintX = {};", hx));
                }
            }
            clear_preview(&app, t, true);
            reattach_window(app.clone(), from, t).await
        };
        if !docked {
            clear_preview(&app, t, false);
            let size = tauri::PhysicalSize::new(w, h);
            let _ = torn.set_size(size);
            resize_torn_window(&app, from, size);
            repaint_nudge_torn(&app, from, size);
        }
    }
}

// After the 1x1 dock-preview shrink, some compositors keep stale frames (trails) until the next real resize.
// Nudge the height by one pixel and back to force a clean repaint, as tear_off_tab already does.
fn repaint_nudge_torn(app: &tauri::AppHandle, win: u32, size: tauri::PhysicalSize<u32>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let mut nudged = size;
        nudged.height = nudged.height.saturating_sub(1);
        resize_torn_window(&app, win, nudged);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        resize_torn_window(&app, win, size);
        if let Some(c) = chrome_for(&app, win) { raise_gtk_widget(&c); }
    });
}

// Moves tab `id` (live webview, not a copy) from window `src` into the freshly built window `n`, and makes the
// next tab active in the old window. Err means nothing was moved and the caller should recreate the tab instead.
fn tear_off_live(app: &tauri::AppHandle, state: &State<'_, TabState>, id: u32, src: u32, n: u32) -> Result<(), String> {
    // Who takes over in the old window, picked before the tab leaves it (same rule close_tab uses).
    let next: Option<u32> = if active_of(app, src) == id {
        let minimized_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let pos = tabs.iter().position(|t| t.id == id).ok_or("no such tab")?;
        let ok = |t: &&Tab| t.id != id && t.win == src && !minimized_ids.contains(&t.id);
        let pick = tabs.iter().skip(pos + 1).find(ok)
            .or_else(|| tabs.iter().take(pos).rev().find(ok))
            .map(|t| t.id);
        if pick.is_none() {
            return Err("no other visible tab to show in the old window".into());
        }
        pick
    } else {
        None
    };

    try_move_tab_live(app, id, n)?;

    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);

    // Old window: show the tab that takes over (cur_win is still the old window here, which wake_tab_if_suspended needs).
    if let Some(nid) = next {
        set_active_of(app, src, nid);
        let _ = wake_tab_if_suspended(app, state, nid);
        wake_tab_if_frozen(app, state, nid);
        if let Some(w) = app.get_window(&win_label(src)) {
            if let Ok(size) = w.inner_size() { layout_single_tab(app, nid, size, hidden); }
        }
        if let Some(wv) = app.get_webview(&tab_label(nid)) { let _ = wv.show(); }
        nudge_tab_repaint(app, nid);
    }

    // New window: the moved tab is its only tab and its active one.
    switch_current_window(app, n);
    if let Some(w) = app.get_window(&win_label(n)) {
        if let Ok(size) = w.inner_size() { resize_torn_window(app, n, size); }
    }
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        let _ = wv.show();
        let _ = wv.set_focus();
    }
    if let Some(c) = chrome_for(app, n) { raise_gtk_widget(&c); }

    let zoom = state.tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|t| t.id == id).map(|t| t.zoom).unwrap_or(1.0);
    apply_bubble_scope(app);
    push_bubble_overlay(app);
    sync_devtools_visibility(app);
    schedule_session_save(app);

    refocus_active_tab_soon(app, n);

    // The new window's chrome may still be loading, so refresh it a few times.
    let app_r = app.clone();
    tauri::async_runtime::spawn(async move {
        for ms in [0u64, 300, 900] {
            if ms > 0 { tokio::time::sleep(std::time::Duration::from_millis(ms)).await; }
            for w in [src, n] {
                if let Some(c) = chrome_for(&app_r, w) {
                    let _ = c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();");
                    if w == n {
                        let _ = c.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, {});", id, zoom));
                    }
                }
                // The new window may not have had its real size yet when the tab was moved in (or was
                // minimized/alt-tabbed meanwhile), which leaves the tab laid out at the wrong size = blank.
                if w == n {
                    if let Some(win) = app_r.get_window(&win_label(n)) {
                        if let Ok(size) = win.inner_size() {
                            if size.width >= 200 && size.height >= 150 { resize_torn_window(&app_r, n, size); }
                        }
                    }
                }
            }
        }
        // Busy is released when tear_off_tab returns; a focus change that happened meanwhile was ignored.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        sync_current_window_to_focus(&app_r);
    });
    Ok(())
}

#[tauri::command]
async fn tear_off_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
    x: f64,
    y: f64,
    followers: Option<Vec<u32>>,
    group: Option<u32>,
) -> Result<u32, String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("bad position".into());
    }
    if WINDOW_OPS_BUSY.swap(true, Ordering::SeqCst) {
        return Err("another window operation is in progress".into());
    }
    let _busy = BusyGuard;
    let (url, src_win, count_in_win) = {
        let tabs = state.tabs.lock().unwrap();
        let t = tabs.iter().find(|t| t.id == id).ok_or("no such tab")?;
        (t.url.clone(), t.win, tabs.iter().filter(|o| o.win == t.win).count())
    };
    if count_in_win <= 1 {
        return Err("cannot tear off the last tab of a window".into());
    }
    if split_partner(id).is_some() { split_clear(&app, id); }
    let url = app
        .get_webview(&tab_label(id))
        .and_then(|wv| live_external_url(&wv))
        .unwrap_or(url);
    if !tab_is_remote(&url) {
        return Err("only web pages can be torn off".into());
    }

    let n = WIN_SEQ.fetch_add(1, Ordering::Relaxed);
    let label = win_label(n);
    let window = tauri::WindowBuilder::new(&app, &label)
        .window_classname("quark")
        .title("Quark")
        .inner_size(900.0, 600.0)
        .position(x, y)
        .decorations(false)
        .build()
        .map_err(|e| e.to_string())?;
    create_chrome_webview(&window)?;

    let app2 = app.clone();
    window.on_window_event(move |ev| {
        match ev {
            tauri::WindowEvent::Resized(size) => {
                if size.width < 200 || size.height < 150 { return; }
                queue_torn_resize(&app2, n, *size);
            }
            tauri::WindowEvent::Focused(f) => {
                eprintln!(">>> QUARK_FOCUS: torn win {} Focused({})", n, f);
                if *f { handle_window_focused(&app2, n); }
            }
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let app3 = app2.clone();
                tauri::async_runtime::spawn(async move { close_torn_window_tabs(app3, n).await; });
            }
            _ => {}
        }
    });

    let _ = app.emit("qb-torn-window", n);

    // Move the live tab into the new window (same page, scroll, video, renderer). If that is not possible
    // (WebKit build, suspended tab, ...) fall back to recreating it from its URL.
    match tear_off_live(&app, &state, id, src_win, n) {
        Ok(()) => {}
        Err(e) => {
            eprintln!(">>> TEAR_OFF tab {} recreated instead of moved: {}", id, e);
            switch_current_window(&app, n);
            {
                let st = app.state::<TabState>();
                new_tab(app.clone(), st, Some(url)).await?;
            }
            close_tab(app.clone(), state.clone(), id).await?;
        }
    }

    // Group tear-off: the rest of the group follows the lead tab into the new window, inside this same window operation.
    if let Some(ids) = followers.filter(|v| !v.is_empty()) {
        let got = tab_group_follow_inner(app.clone(), ids, n, group.unwrap_or(0), false).await;
        eprintln!(">>> GROUP TEAR followers moved: {:?}", got);
    }

    let app_bg = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        for w in [n, src_win] {
            let Some(win) = app_bg.get_window(&win_label(w)) else { continue };
            if w == src_win {
                let a = active_of(&app_bg, w);
                if let Some(wv) = app_bg.get_webview(&tab_label(a)) { let _ = wv.show(); }
            }
            if let Ok(size) = win.inner_size() {
                let mut nudged = size;
                nudged.height = nudged.height.saturating_sub(1);
                resize_torn_window(&app_bg, w, nudged);
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                resize_torn_window(&app_bg, w, size);
            }
            if let Some(c) = chrome_for(&app_bg, w) { raise_gtk_widget(&c); }
        }
    });
    Ok(n)
}

#[tauri::command]
fn bubble_snapshot(app: tauri::AppHandle, webview: tauri::Webview, data: String) -> Result<(), String> {
    let Some(id) = tab_id_of(&webview) else { return Ok(()) };
    if !data.starts_with("data:image/") || data.len() > 2_000_000 { return Ok(()); }
    store_snapshot(&app, id, data);
    Ok(())
}

#[tauri::command]
fn get_bubble_snapshot(app: tauri::AppHandle, id: u32) -> Option<String> {
    app.state::<BubbleSnaps>().0.lock().unwrap().get(&id).map(|e| e.1.clone())
}

// Per-tab (CPU % of total machine, RAM MB), polled by the tab overview. CPU needs two samples, hence the polling.
#[tauri::command]
fn get_tab_usage(state: State<'_, TabState>) -> std::collections::HashMap<u32, (f32, Option<u64>)> {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1) as f32;
    let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    tabs.iter().map(|t| {
        if t.suspended { return (t.id, (0.0, None)); }
        match t.pid {
            Some(pid) => (t.id, (proc_cpu_percent(pid) / cores, read_pss_kb(pid).map(|kb| kb / 1024))),
            None => (t.id, (0.0, None)),
        }
    }).collect()
}

#[tauri::command]
async fn show_tab_preview(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    id: u32,
    x: f64,
    theme: serde_json::Value,
    hide_url: Option<bool>,
) -> Result<(), String> {
    let win = win_of_label(webview.label());
    let my_gen = tab_preview_gen_bump(win);
    let active = active_of(&app, win);
    let info = {
        let state = app.state::<TabState>();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let found = tabs.iter().find(|t| t.id == id).map(|t| {
            (t.title.clone(), t.url.clone(), t.pid, t.suspended, t.frozen, t.pinned, t.muted, t.audio_playing)
        });
        found
    };
    let Some((title, url, pid, suspended, frozen, pinned, muted, audio)) = info else { return Ok(()) };

    let mem_mb: Option<u64> = if suspended {
        None
    } else {
        pid.and_then(read_pss_kb).map(|kb| kb / 1024)
    };

    let cached = |app: &tauri::AppHandle| -> Option<String> {
        app.state::<BubbleSnaps>().0.lock().unwrap().get(&id).map(|e| e.1.clone())
    };
    let mut snap = cached(&app);
    if id == active {
        // Visible tab: the screenshot is taken from the page surface, so it would include any preview card already drawn in the
        // page (hovering from tab to tab) and show a card inside the card. Hide the old card, take the shot, then wait for it.
        if let Some(wv) = app.get_webview(&tab_label(active)) {
            wv.eval("window.__qbTabPreviewMask && window.__qbTabPreviewMask();").ok();
        }
        let before = snapshot_version(&app, id);
        request_snapshot(&app, id);
        for _ in 0..8 {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            if snapshot_version(&app, id) != before { break; }
        }
        snap = cached(&app);
    }

    // The pointer left (hide_tab_preview) or moved to another tab (newer show) while we waited: don't show a stale card.
    if tab_preview_gen_get(win) != my_gen || active_of(&app, win) != active { return Ok(()); }

    let payload = serde_json::json!({
        "x": x,
        "title": title,
        "url": url,
        "memMb": mem_mb,
        "snap": snap,
        "active": id == active,
        "pinned": pinned,
        "muted": muted,
        "audio": audio,
        "suspended": suspended,
        "frozen": frozen,
        "hideUrl": hide_url.unwrap_or(false),
        "theme": theme,
    });

    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(QB_TAB_PREVIEW_JS).ok();
        wv.eval(&format!("window.__qbTabPreview && window.__qbTabPreview({});", payload)).ok();
        let mut shown = TAB_PREVIEW_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        shown.retain(|e| e.0 != win);
        shown.push((win, active));
        let mut hov = HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner());
        hov.retain(|e| e.0 != win);
        hov.push((win, id));
    }
    Ok(())
}

// (window, tab id) of the tab whose hover card is showing, i.e. the tab the pointer is over. Backspace closes it.
static HOVERED_TAB: std::sync::Mutex<Vec<(u32, u32)>> = std::sync::Mutex::new(Vec::new());

fn hovered_tab_now() -> bool {
    !HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

// Called by the Backspace key hook after it checked that no text field has focus. Pinned tabs are left alone.
#[tauri::command]
async fn close_hovered_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let Some((win, id)) = HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner()).last().copied() else { return Ok(()) };
    let pinned = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|t| t.id == id).map(|t| t.pinned);
    match pinned {
        None => { HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.1 != id); return Ok(()); }
        Some(true) => return Ok(()),
        Some(false) => {}
    }
    let active_before = active_of(&app, win);
    HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.1 != id);
    // Take the card down first so it doesn't linger over the page while the tab goes away.
    tab_preview_gen_bump(win);
    TAB_PREVIEW_SHOWN.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != win);
    if let Some(wv) = app.get_webview(&tab_label(active_before)) {
        wv.eval("window.__qbTabPreviewHide && window.__qbTabPreviewHide();").ok();
    }
    close_tab(app, state, id).await
}

#[tauri::command]
fn hide_tab_preview(app: tauri::AppHandle, webview: tauri::Webview) -> Result<(), String> {
    let win = win_of_label(webview.label());
    tab_preview_gen_bump(win);
    HOVERED_TAB.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != win);
    let tab = {
        let mut shown = TAB_PREVIEW_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        shown.iter().position(|e| e.0 == win).map(|i| shown.remove(i).1)
    };
    // Hide in the tab that showed it, and also in the currently active tab in case the card was drawn in a tab we have since left.
    let active = active_of(&app, win);
    for t in [tab, Some(active)].into_iter().flatten().collect::<std::collections::BTreeSet<u32>>() {
        if let Some(wv) = app.get_webview(&tab_label(t)) {
            wv.eval("window.__qbTabPreviewHide && window.__qbTabPreviewHide();").ok();
        }
    }
    Ok(())
}

// Keeps the cached screenshot of the visible tab fresh. A hidden tab can't be
// captured reliably, so only the active tab of the calling window is honoured.
#[tauri::command]
fn capture_tab_preview(app: tauri::AppHandle, webview: tauri::Webview, id: u32) -> Result<(), String> {
    let win = win_of_label(webview.label());
    let card_up = TAB_PREVIEW_SHOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.0 == win);
    if !card_up && active_of(&app, win) == id {
        request_snapshot(&app, id);
    }
    Ok(())
}

#[tauri::command]
async fn focus_minimized_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    minimized: State<'_, MinimizedTabs>,
    focus: State<'_, FocusedBubble>,
    id: u32,
) -> Result<(), String> {
    if !minimized.0.lock().unwrap().contains(&id) { return Ok(()); }
    {
        let tabs = state.tabs.lock().unwrap();
        let t = tabs.iter().find(|t| t.id == id);
        eprintln!(
            ">>> QUARK_BUBBLE_FOCUS click id={} already_focused={} webview={} suspended={:?} loading={:?} frozen={:?} pid={:?} url={:?}",
            id,
            focus.0.lock().unwrap().as_ref() == Some(&id),
            app.get_webview(&tab_label(id)).is_some(),
            t.map(|t| t.suspended), t.map(|t| t.loading), t.map(|t| t.frozen), t.and_then(|t| t.pid),
            t.map(|t| t.url.chars().take(80).collect::<String>()),
        );
    }
    bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).insert(id, std::time::Instant::now());
    // Keep the snapshot card up until the live view proves it is painting (see bubble_alive).
    if focus.0.lock().unwrap().as_ref() != Some(&id) {
        bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    }
    // Clicking an already-focused bubble no longer returns early: if the card still receives the click, the live
    // webview is not actually on top, so we show/raise it again below instead of doing nothing.
    // A suspended / never-fully-loaded tab has no webview (it was closed to free memory), so there is nothing to
    // show and the bubble would stay stuck on its snapshot. Recreate it first, like restore_minimized_tab does.
    if let Err(e) = wake_tab_if_suspended(&app, &state, id) {
        eprintln!("[QUARK] focus_minimized_tab {}: wake failed: {}", id, e);
        return Err(e);
    }
    let prev = focus.0.lock().unwrap().replace(id);
    if let Some(p) = prev { if p != id { idle_bubble(&app, p); } }
    wake_tab_if_frozen(&app, &state, id);
    if app.get_webview(&tab_label(id)).is_none() {
        // Still no webview: don't leave the bubble marked as focused, or it can never be clicked again.
        *focus.0.lock().unwrap() = None;
        push_bubble_overlay(&app);
        return Ok(());
    }
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.show().ok();
        let active = *state.active.lock().unwrap();
        restack_above(&app, &wv, &tab_label(active));
        wv.set_focus().ok();
        wv.eval("window.__qbBubbleSync && window.__qbBubbleSync();").ok();
    }
    relayout_minimized_bubbles(&app);

    // A webview that was hidden can come back on screen without ever painting (it stays transparent, so you only see the
    // snapshot card underneath). Nudge its size and force a reflow shortly after showing it so WebKit repaints.
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        for delay in [60u64, 250] {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            if *app2.state::<FocusedBubble>().0.lock().unwrap() != Some(id) { return; }
            let Some((_, x, y, w, h)) = compute_bubble_rects(&app2).into_iter().find(|r| r.0 == id) else { return };
            let Some(wv) = app2.get_webview(&tab_label(id)) else { return };
            wv.set_bounds(tauri::Rect {
                position: tauri::Position::Logical(LogicalPosition::new(x, y)),
                size: tauri::Size::Logical(LogicalSize::new(w + 1.0, h)),
            }).ok();
            force_gtk_bounds(&wv, x as i32, y as i32, (w + 1.0) as i32, h as i32);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            wv.set_bounds(tauri::Rect {
                position: tauri::Position::Logical(LogicalPosition::new(x, y)),
                size: tauri::Size::Logical(LogicalSize::new(w, h)),
            }).ok();
            force_gtk_bounds(&wv, x as i32, y as i32, w as i32, h as i32);
            wv.eval("(function(){var d=document.documentElement;if(!d)return;d.style.transform='translateZ(0)';void d.offsetHeight;d.style.transform='';})();").ok();
        }
    });

    // Health check: a webview that is really on screen runs requestAnimationFrame. If it never answers, the live view
    // is blank/dead (this is the "one click snapshot, next click gone" loop), so rebuild its webview from the tab's URL.
    let app3 = app.clone();
    tauri::async_runtime::spawn(async move {
        let ping = "requestAnimationFrame(function(){try{window.__TAURI__.core.invoke('bubble_alive');}catch(e){}});";
        // Rebuilding the webview reloads the page, so only do it as a last resort. A freshly shown (or heavy) page can
        // take a couple of seconds to run its first animation frame, so keep re-pinging for ~5s before giving up.
        for _ in 0..10 {
            if let Some(wv) = app3.get_webview(&tab_label(id)) {
                wv.eval(ping).ok();
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if *app3.state::<FocusedBubble>().0.lock().unwrap() != Some(id) { return; }
            if bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).contains(&id) { return; }
            if bubble_is_dragging(id) { return; }
        }
        if bubble_is_dragging(id) { return; }
        eprintln!(">>> QUARK_BUBBLE_FOCUS id={} live view never painted (no animation frame) - rebuilding its webview", id);
        if let Some(wv) = app3.get_webview(&tab_label(id)) {
            forget_snap_observer(id);
            if wv.close().is_err() { force_destroy_gtk_widget(&wv); }
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        {
            let st = app3.state::<TabState>();
            if let Some(t) = st.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
                t.suspended = true;
                t.pid = None;
            }
            if let Err(e) = wake_tab_if_suspended(&app3, &st, id) {
                eprintln!(">>> QUARK_BUBBLE_FOCUS id={} rebuild failed: {}", id, e);
                return;
            }
        }
        bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).insert(id, std::time::Instant::now());
        relayout_minimized_bubbles(&app3);
        if let Some(wv) = app3.get_webview(&tab_label(id)) {
            wv.show().ok();
            let active = *app3.state::<TabState>().active.lock().unwrap();
            restack_above(&app3, &wv, &tab_label(active));
            wv.set_focus().ok();
            wv.eval("window.__qbBubbleSync && window.__qbBubbleSync();").ok();
        }
        // Keep asking the rebuilt view to prove it paints; the snapshot card goes away as soon as it does.
        bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if *app3.state::<FocusedBubble>().0.lock().unwrap() != Some(id) { return; }
            if bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).contains(&id) { return; }
            if let Some(wv) = app3.get_webview(&tab_label(id)) { wv.eval(ping).ok(); }
        }
    });
    Ok(())
}

#[tauri::command]
fn bubble_alive(app: tauri::AppHandle, webview: tauri::Webview) {
    if let Some(id) = tab_id_of(&webview) {
        let newly = bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
        // The live view has painted: now it is safe to drop the snapshot card that was covering for it.
        if newly { push_bubble_overlay(&app); }
    }
}

#[tauri::command]
fn blur_minimized_bubbles(app: tauri::AppHandle, webview: tauri::Webview, focus: State<'_, FocusedBubble>) {
    let caller = tab_id_of(&webview);
    let id = {
        let f = focus.0.lock().unwrap();
        if caller.is_some() && *f == caller { return; }
        match *f { Some(id) => id, None => return }
    };
    // Right after a bubble is focused (or its webview rebuilt) the page loading / the new webview grabbing focus makes
    // other webviews report a blur, which used to send the bubble straight back to its snapshot. Ignore blurs for a few
    // seconds after focusing.
    let recently_focused = || bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner())
        .get(&id).map(|t| t.elapsed() < std::time::Duration::from_millis(4000)).unwrap_or(false);
    if bubble_is_dragging(id) { return; }
    if recently_focused() {
        // Clicked out during the grace window: don't drop the blur, re-check once the window has passed
        // (otherwise the bubble stays "focused" under the page with its snapshot card suppressed = it vanishes).
        let stamp0 = bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied();
        tauri::async_runtime::spawn(async move {
            let remaining = stamp0.map(|t| std::time::Duration::from_millis(4000).saturating_sub(t.elapsed())).unwrap_or_default();
            tokio::time::sleep(remaining + std::time::Duration::from_millis(200)).await;
            let stamp1 = bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied();
            if stamp0 != stamp1 || bubble_is_dragging(id) { return; }
            if !cur_window(&app).and_then(|w| w.is_focused().ok()).unwrap_or(true) { return; }
            let taken = {
                let f = app.state::<FocusedBubble>();
                let mut g = f.0.lock().unwrap();
                if *g == Some(id) { g.take() } else { None }
            };
            if let Some(id) = taken { idle_bubble(&app, id); }
        });
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        if bubble_is_dragging(id) { return; }
        let window_focused = cur_window(&app).and_then(|w| w.is_focused().ok()).unwrap_or(true);
        if !window_focused { return; }
        if bubble_focus_stamp().lock().unwrap_or_else(|e| e.into_inner())
            .get(&id).map(|t| t.elapsed() < std::time::Duration::from_millis(4000)).unwrap_or(false) { return; }
        let taken = {
            let f = app.state::<FocusedBubble>();
            let mut g = f.0.lock().unwrap();
            if *g == Some(id) { g.take() } else { None }
        };
        if let Some(id) = taken { idle_bubble(&app, id); }
    });
}

#[tauri::command]
async fn rehome_minimized_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    minimized: State<'_, MinimizedTabs>,
    homes: State<'_, BubbleHome>,
    id: u32,
    target: u32,
) -> Result<bool, String> {
    if id == target { return Ok(false); }
    let (id_min, target_min) = {
        let m = minimized.0.lock().unwrap();
        (m.contains(&id), m.contains(&target))
    };
    if !id_min || target_min { return Ok(false); }
    if !state.tabs.lock().unwrap().iter().any(|t| t.id == target) { return Ok(false); }
    {
        let mut h = homes.0.lock().unwrap();
        if h.get(&id).copied() == Some(target) { return Ok(true); }
        h.insert(id, target);
    }
    apply_bubble_scope(&app);
    push_bubble_overlay(&app);
    relayout_minimized_bubbles(&app);
    Ok(true)
}

#[tauri::command]
async fn drop_minimized_tab(app: tauri::AppHandle, id: u32, drop_x: Option<f64>) -> Result<(), String> {
    let Some(js_x) = drop_x else {
        return restore_minimized_tab(app.clone(), app.state::<TabState>(), app.state::<MinimizedTabs>(), id, None).await;
    };
    let real_x = cursor_window_x(&app);
    eprintln!(">>> BUBBLE_DROP id={} js_x={} cursor_x={:?}", id, js_x, real_x);
    let drop_x = real_x.unwrap_or(js_x);
    if let Some(chrome_wv) = chrome_wv(&app) {
        eprintln!(">>> BUBBLE_DROP evaluating in chrome with x={}", drop_x);
        if chrome_wv.eval(&format!(
            "if (window.__qbDropMinimized) window.__qbDropMinimized({}, {}); else window.__TAURI__.core.invoke('restore_minimized_tab', {{ id: {}, dropX: {} }});",
            id, drop_x, id, drop_x
        )).is_ok() {
            return Ok(());
        }
    }
    restore_minimized_tab(app.clone(), app.state::<TabState>(), app.state::<MinimizedTabs>(), id, Some(drop_x)).await
}

#[tauri::command]
async fn restore_minimized_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    minimized: State<'_, MinimizedTabs>,
    id: u32,
    drop_x: Option<f64>,
) -> Result<(), String> {
    let from_rect = compute_bubble_rects(&app).into_iter()
        .find(|(bid, ..)| *bid == id)
        .map(|(_, x, y, w, h)| (x, y, w, h));

    {
        let mut m = minimized.0.lock().unwrap();
        let Some(pos) = m.iter().position(|&x| x == id) else { return Ok(()); };
        m.remove(pos);
    }
    minimized.1.lock().unwrap().remove(&id);
    {
        let focus = app.state::<FocusedBubble>();
        let mut f = focus.0.lock().unwrap();
        if *f == Some(id) { *f = None; }
    }
    app.state::<BubbleSnaps>().0.lock().unwrap().remove(&id);

    if let Some(wv) = app.get_webview(&tab_label(id)) {
    wv.eval("window.__qbBubbleSync && window.__qbBubbleSync();").ok();
}

    let old_active = *state.active.lock().unwrap();
    if old_active != id {
        close_tab_context_menu(&app, old_active);
        if let Some(wv) = app.get_webview(&tab_label(old_active)) {
            wv.hide().ok();
        }
    }

    wake_tab_if_suspended(&app, &state, id)?;

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("window.__qbBubbleRestoring && window.__qbBubbleRestoring({});", id)).ok();
    }

    let real_zoom = state.tabs.lock().unwrap().iter().find(|t| t.id == id).map(|t| t.zoom).unwrap_or(1.0);
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.show().ok();
        wv.set_focus().ok();
        if let (Some(from_rect), Some(to_rect)) = (from_rect, full_tab_rect(&app)) {
            animate_webview_bounds(
                app.clone(),
                tab_label(id),
                (from_rect.0, from_rect.1, from_rect.2, from_rect.3, minimized_bubble_zoom(from_rect.2)),
                (to_rect.0, to_rect.1, to_rect.2, to_rect.3, real_zoom),
                |_app| {},
            );
        } else {
            if let Some(to_rect) = full_tab_rect(&app) {
                wv.set_bounds(tauri::Rect {
                    position: tauri::Position::Logical(LogicalPosition::new(to_rect.0, to_rect.1)),
                    size: tauri::Size::Logical(LogicalSize::new(to_rect.2, to_rect.3)),
                }).ok();
                force_gtk_bounds(&wv, to_rect.0 as i32, to_rect.1 as i32, to_rect.2 as i32, to_rect.3 as i32);
            }
            qb_set_bubble_zoom(&app, &wv, real_zoom);
        }
    }

    *state.active.lock().unwrap() = id;
    apply_bubble_scope(&app);
    push_bubble_overlay(&app);
    sync_devtools_visibility(&app);

    if let Some(chrome_wv) = chrome_wv(&app) {
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if (window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    relayout_minimized_bubbles(&app);

    if let Some(x) = drop_x {
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval(&format!(
                "window.__qbDropTabAtX && window.__qbDropTabAtX({}, {});", id, x
            )).ok();
        }
    }
    Ok(())
}

#[tauri::command]
fn raise_chrome_for_menu(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let Some(chrome_wv) = chrome_wv(&app) else { return Ok(()); };
    let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    for id in ids {
        restack_above(&app, &chrome_wv, &tab_label(id));
    }
    raise_gtk_widget(&chrome_wv);
    Ok(())
}

#[tauri::command]
async fn move_minimized_bubble(
    app: tauri::AppHandle,
    minimized: State<'_, MinimizedTabs>,
    id: u32,
    x: f64,
    y: f64,
    settle: bool,
) -> Result<(), String> {
    if !minimized.0.lock().unwrap().contains(&id) { return Ok(()); }

    let (window_w, window_h) = cur_window(&app)
        .and_then(|w| {
            let scale = w.scale_factor().unwrap_or(1.0);
            w.inner_size().ok().map(|s| s.to_logical::<f64>(scale))
        })
        .map(|l| (l.width, l.height))
        .unwrap_or((x + QB_BUBBLE_W, y + QB_BUBBLE_H));

    let (_, _, ew, eh) = compute_bubble_rects(&app).into_iter()
        .find(|(bid, ..)| *bid == id)
        .map(|(_, rx, ry, rw, rh)| (rx, ry, rw, rh))
        .unwrap_or((0.0, 0.0, QB_BUBBLE_W, QB_BUBBLE_H));

    let (cx, cy, cw, ch) = clamp_bubble_rect(x, y, ew, eh, window_w, window_h);

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(cx, cy)),
            size: tauri::Size::Logical(LogicalSize::new(cw, ch)),
        }).ok();
        force_gtk_bounds(&wv, cx as i32, cy as i32, cw as i32, ch as i32);
    }

    if settle {
        minimized.1.lock().unwrap().insert(id, (cx, cy, cw, ch));
        relayout_minimized_bubbles(&app);
    }

    Ok(())
}

#[tauri::command]
async fn resize_minimized_bubble(
    app: tauri::AppHandle,
    minimized: State<'_, MinimizedTabs>,
    id: u32,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    settle: bool,
) -> Result<(), String> {
    if !minimized.0.lock().unwrap().contains(&id) { return Ok(()); }

    let (window_w, window_h) = cur_window(&app)
        .and_then(|win| {
            let scale = win.scale_factor().unwrap_or(1.0);
            win.inner_size().ok().map(|s| s.to_logical::<f64>(scale))
        })
        .map(|l| (l.width, l.height))
        .unwrap_or((w + QB_BUBBLE_MARGIN, h + QB_BUBBLE_MARGIN));

    let (cx, cy, cw, ch) = clamp_bubble_rect(x, y, w, h, window_w, window_h);

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(cx, cy)),
            size: tauri::Size::Logical(LogicalSize::new(cw, ch)),
        }).ok();
        force_gtk_bounds(&wv, cx as i32, cy as i32, cw as i32, ch as i32);
        qb_set_bubble_zoom(&app, &wv, minimized_bubble_zoom(cw));
    }

    if settle {
        minimized.1.lock().unwrap().insert(id, (cx, cy, cw, ch));
        relayout_minimized_bubbles(&app);
    }

    Ok(())
}

#[tauri::command]
async fn close_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    // Closing either pane ends the split; the surviving pane goes back to full size first.
    if split_partner(id).is_some() { split_clear(&app, id); }
    let r = close_tab_inner(app.clone(), state, id).await;
    split_enforce(&app);
    r
}

async fn close_tab_inner(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    hard_unfreeze_tab(&app, id, "tab closing");
    custom_tab_titles().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    schedule_session_save(&app);
    schedule_malloc_trim();
    clear_devtools_if_owner(&app, id);
    schedule_renderer_recycle_check(&app);
    let closed_win = tab_win(&app, id);
    let active = active_of(&app, closed_win);
    let closing_pid = state.tabs.lock().unwrap().iter().find(|t| t.id == id).and_then(|t| t.pid);

    let is_last_tab = {
        let tabs = state.tabs.lock().unwrap();
        tabs.len() == 1 && tabs[0].id == id
    };
    if is_last_tab {
        eprintln!(">>> QUARK_EXIT: last tab ({}) closed, exiting", id);
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            let _ = wv.hide();
        }
        save_current_session(&app);
        app.exit(0);
        return Ok(());
    }

    let switch = {
        let mut tabs = state.tabs.lock().unwrap();
        let pos = match tabs.iter().position(|t| t.id == id) {
            Some(p) => p,
            None => return Ok(()),
        };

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

        let minimized_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap().clone())
            .unwrap_or_default();
        let visible_left = tabs.iter().any(|t| t.win == closed_win && !minimized_ids.contains(&t.id));

        let switch = if closed_win != 0 && !tabs.iter().any(|t| t.win == closed_win) {
            None
        } else if tabs.is_empty() || !visible_left {
            let mut next_id_lock = state.next_id.lock().unwrap();
            let new_id = *next_id_lock;
            *next_id_lock += 1;
            tabs.push(Tab { win: closed_win, id: new_id, title: "New Tab".into(), url: DEFAULT_URL.into(), pid: None, muted: false, audio_playing: false, pinned: false, zoom: 1.0, nav_stack: vec![DEFAULT_URL.into()], nav_index: 0, suppress_push: false, suspended: false, frozen: false, loading: true });
            Some((new_id, DEFAULT_URL.to_string(), true))
        } else if active == id {
            let pick = tabs.iter().skip(pos).find(|t| t.win == closed_win && !minimized_ids.contains(&t.id))
                .or_else(|| tabs.iter().take(pos).rev().find(|t| t.win == closed_win && !minimized_ids.contains(&t.id)))
                .unwrap_or(&tabs[pos.min(tabs.len() - 1)]);
            Some((pick.id, pick.url.clone(), false))
        } else {
            None
        };
        switch
    };

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        let _ = wv.hide();
        // hide() alone can leave the closed tab's last frame painted on top of the next tab (seen after tearing
        // off a YouTube tab). Also collapse it to nothing so it cannot cover anything while it is being torn down.
        let _ = wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(1.0, 1.0)),
        });
    }

    if let Some(health) = app.try_state::<TabHealthState>() {
        health.last_heartbeat.lock().unwrap().remove(&id);
        woken_loading().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        health.hot_ticks.lock().unwrap().remove(&id);
        health.warned.lock().unwrap().remove(&id);
    }

    if let Some(f) = app.try_state::<FocusedBubble>() {
        let mut f = f.0.lock().unwrap();
        if *f == Some(id) { *f = None; }
    }
    if let Some(sn) = app.try_state::<BubbleSnaps>() { sn.0.lock().unwrap().remove(&id); }

    if let Some(minimized) = app.try_state::<MinimizedTabs>() {
        let mut m = minimized.0.lock().unwrap();
        if let Some(pos) = m.iter().position(|&x| x == id) {
            m.remove(pos);
            drop(m);
            minimized.1.lock().unwrap().remove(&id);
            relayout_minimized_bubbles(&app);
        }
    }

    if let Some((next_id, next_url, is_new)) = switch {
        set_active_of(&app, closed_win, next_id);
        sync_devtools_visibility(&app);

        if is_new {
            if let Some(window) = window_for(&app, closed_win) {
                create_child_webview(&window, next_id, &next_url, true)?;
            }
        } else {
            wake_tab_if_suspended(&app, &state, next_id)?;
            wake_tab_if_frozen(&app, &state, next_id);
            if let Some(window) = window_for(&app, closed_win) {
                if let Ok(size) = window.inner_size() {
                    let hidden = app.try_state::<ChromeVisibility>()
                        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
                        .unwrap_or(false);
                    layout_single_tab(&app, next_id, size, hidden);
                }
            }
            if let Some(wv) = app.get_webview(&tab_label(next_id)) {
                wv.show().map_err(|e| e.to_string())?;
                wv.set_focus().map_err(|e| e.to_string())?;
            }
            nudge_tab_repaint(&app, next_id);
        }
    }

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        eprintln!("[QB_CLOSE_DEBUG] close_tab({}) calling wv.close()", id);
        forget_snap_observer(id);
        watch_old_renderer(&app, id, closing_pid);
        match wv.close() {
            Ok(()) => {
                eprintln!("[QB_CLOSE_DEBUG] close_tab({}) wv.close() returned Ok", id);
            }
            Err(e) => {
                eprintln!("[QUARK] wv.close() failed for tab {}: {} - forcing raw GTK destroy instead", id, e);
                force_destroy_gtk_widget(&wv);
                eprintln!("[QB_CLOSE_DEBUG] close_tab({}) force_destroy_gtk_widget done", id);
            }
        }
    } else {
        eprintln!("[QB_CLOSE_DEBUG] close_tab({}) - no webview found for this id!", id);
    }

    apply_bubble_scope(&app);
    push_bubble_overlay(&app);

    let window_empty = closed_win != 0
        && !state.tabs.lock().unwrap().iter().any(|t| t.win == closed_win);
    if window_empty {
        close_torn_window(&app, closed_win);
    } else if let Some(chrome_wv) = chrome_for(&app, closed_win) {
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
        state.tabs.lock().unwrap().push(Tab { win: cur_win(),
            id,
            title: "Restoring...".into(),
            url: url.clone(),
            pid: None,
            muted: false,
            audio_playing: false,
            pinned: false,
            zoom: 1.0,
            nav_stack: vec![url.clone()],
            nav_index: 0,
            suppress_push: false, suspended: false, frozen: false,
            loading: true,
        });
        close_tab_context_menu(&app, old_active);
        if let Some(wv) = app.get_webview(&tab_label(old_active)) {
            wv.hide().map_err(|e| e.to_string())?;
        }
        *state.active.lock().unwrap() = id;
        apply_bubble_scope(&app);
        sync_devtools_visibility(&app);
        if let Some(window) = cur_window(&app) {
            create_child_webview(&window, id, &url, true)?;
        }
        if let Some(chrome_wv) = chrome_wv(&app) {

            raise_gtk_widget(&chrome_wv);

            chrome_wv.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, 1.0);", id)).ok();
        }
    }
    Ok(())
}

#[tauri::command]
fn get_recent_sites(state: tauri::State<'_, DbState>, limit: Option<u32>) -> Result<Vec<RecentSite>, String> {
    let limit = (limit.unwrap_or(30) as i64).clamp(1, RECENT_SITES_MAX);
    let conn = state.conn.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT host, url, title FROM recent_sites ORDER BY visited_at DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit], |row| {
            Ok(RecentSite {
                host: row.get(0)?,
                url: row.get(1)?,
                title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

#[tauri::command]
fn delete_recent_site(state: tauri::State<'_, DbState>, host: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM recent_sites WHERE host = ?1", params![host])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn add_to_history(
    state: State<'_, TabState>,
    db: State<'_, DbState>,
    tracking: tauri::State<'_, HistoryTrackingState>,
    title: String,
    url: String,
) {

    if !tracking.0.load(Ordering::SeqCst) {
        return;
    }
    if url.is_empty() || url.contains("home.html") || url.contains("error.html") || url.contains("about:blank") {
        return;
    }
    log_recent_site(&db, &title, &url);
    let mut history_list = state.history.lock().unwrap();
    // Paging through results (search.html?q=hello&p=2, &p=3 ...) is the same search: update the existing entry
    // instead of adding one "Search: hello" row per page.
    let search_key = |u: &str| -> Option<String> {
        if !u.contains("search.html?") { return None; }
        let (base, query) = u.split_once('?')?;
        let kept: Vec<&str> = query.split('&').filter(|kv| !kv.starts_with("p=")).collect();
        Some(format!("{}?{}", base, kept.join("&")))
    };
    if let Some(last) = history_list.last_mut() {
        if last.url == url {
            return;
        }
        if let (Some(a), Some(b)) = (search_key(&last.url), search_key(&url)) {
            if a == b {
                last.url = url;
                last.title = title;
                return;
            }
        }
    }
    history_list.push(BookmarkItem { title, url, group: String::new() });
}

#[tauri::command]
fn get_history(state: State<'_, TabState>) -> Vec<BookmarkItem> {
    let history_list = state.history.lock().unwrap();

    history_list.iter().cloned().rev().collect()
}

#[tauri::command]
fn delete_history(state: State<'_, TabState>, url: String) -> Result<(), String> {
    state.history.lock().unwrap().retain(|item| item.url != url);
    Ok(())
}

#[tauri::command]
async fn navigate(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    state: State<'_, TabState>,
    url: String,
) -> Result<(), String> {
    let caller_tab = webview.label().strip_prefix("tab-")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|id| state.tabs.lock().unwrap().iter().any(|t| t.id == *id));
    let active = caller_tab.unwrap_or_else(|| *state.active.lock().unwrap());
    {
        let mut b = BLANK_TABS.lock().unwrap();
        b.retain(|x| *x != active);
        if url.trim() == "about:blank" { b.push(active); }
    }

    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
        tab.url = url.clone();
    }

    schedule_session_save(&app);
    perform_navigation(&app, active, &url);

    Ok(())
}

#[tauri::command]
fn rename_tab(app: tauri::AppHandle, state: State<TabState>, id: u32, name: String) {
    let name: String = name.trim().chars().take(200).collect();
    eprintln!(">>> QUARK_RENAME: tab {} -> {:?}", id, name);
    if name.is_empty() {
        custom_tab_titles().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let live = app.get_webview(&tab_label(id));
        let fallback = {
            let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
            match tabs.iter_mut().find(|t| t.id == id) {
                Some(t) => {
                    let host = url::Url::parse(&t.url).ok().and_then(|u| u.host_str().map(|h| h.to_string()));
                    t.title = host.unwrap_or_else(|| t.url.clone());
                    true
                }
                None => false,
            }
        };
        if fallback {
            if let Some(wv) = live {
                let _ = wv.eval("try{window.__TAURI__.core.invoke('update_title',{title:document.title||location.hostname,url:location.href}).catch(function(){});}catch(e){}");
            }
        }
    } else {
        custom_tab_titles().lock().unwrap_or_else(|e| e.into_inner()).insert(id, name.clone());
        if let Some(t) = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|t| t.id == id) {
            t.title = name;
        }
    }
    schedule_session_save(&app);
    if let Some(c) = chrome_wv(&app) {
        let _ = c.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();");
    }
    if let Some(v) = app.get_webview(VTABS_LABEL) {
        let _ = v.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();");
    }
}

#[tauri::command]
fn update_title(webview: tauri::Webview, state: State<TabState>, title: String, url: String) {

    let label = webview.label();
    let tab_id = label
        .strip_prefix("tab-")
        .and_then(|s| s.parse::<u32>().ok());

    if let Some(id) = tab_id {
        if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
            tab.title = custom_tab_title(id).unwrap_or(title);
            tab.url = url.clone();
            tab.loading = false;

            if tab.suppress_push {

                tab.suppress_push = false;
            } else {

                let prev_match = tab.nav_index > 0 && tab.nav_stack.get(tab.nav_index - 1) == Some(&url);
                let next_match = tab.nav_stack.get(tab.nav_index + 1) == Some(&url);
                if prev_match {
                    tab.nav_index -= 1;
                } else if next_match {
                    tab.nav_index += 1;
                } else {
                    tab.nav_stack.truncate(tab.nav_index + 1);
                    if tab.nav_stack.last() != Some(&url) {
                        tab.nav_stack.push(url);
                        tab.nav_index = tab.nav_stack.len() - 1;
                    }
                }
            }
        }
    }

    schedule_session_save(webview.app_handle());
    if let Some(chrome_wv) = chrome_wv(&webview.app_handle()) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
}

#[tauri::command]
fn nav_back(app: tauri::AppHandle, state: State<'_, TabState>) {
    let active = *state.active.lock().unwrap();
    if try_recycle_for_history_nav(&app, &state, active, true) { return; }
    if hung_history_nav(&app, &state, active, -1) { return; }

    #[cfg(webkit)]
    {
        if let Some(wv) = app.get_webview(&tab_label(active)) {
            if webkit_can_go(&wv, true) {
                let _ = wv.with_webview(|webview| {
                    use webkit2gtk::WebViewExt;
                    webview.inner().go_back();
                });
                return;
            }
            eprintln!(">>> QUARK_NAV: WebKit has no back history for tab {} (webview was likely recreated); using tab nav_stack", active);
        }
    }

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
    if try_recycle_for_history_nav(&app, &state, active, false) { return; }
    if hung_history_nav(&app, &state, active, 1) { return; }

    #[cfg(webkit)]
    {
        if let Some(wv) = app.get_webview(&tab_label(active)) {
            if webkit_can_go(&wv, false) {
                let _ = wv.with_webview(|webview| {
                    use webkit2gtk::WebViewExt;
                    webview.inner().go_forward();
                });
                return;
            }
            eprintln!(">>> QUARK_NAV: WebKit has no forward history for tab {}; using tab nav_stack", active);
        }
    }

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
fn nav_history_tab(app: tauri::AppHandle, id: u32, back: bool) {
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    #[cfg(webkit)]
    {
        let _ = wv.with_webview(move |w| {
            use webkit2gtk::WebViewExt;
            if back { w.inner().go_back(); } else { w.inner().go_forward(); }
        });
    }
    #[cfg(not(webkit))]
    {
        wv.eval(if back { "history.back();" } else { "history.forward();" }).ok();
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
    let picked = tokio::task::spawn_blocking(|| run_file_dialog(false, "Select Wallpaper", None, true))
        .await
        .map_err(|e| e.to_string())??;
    let Some(path_str) = picked else { return Ok(None) };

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
async fn get_passwords_for_origin(
    app_handle: tauri::AppHandle,
    origin: String,
) -> Result<Vec<SavedPassword>, String> {
    get_passwords_for_origin_impl(&app_handle, &origin)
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
fn report_url(webview: tauri::Webview, state: State<TabState>, url: String) {
    if !url.starts_with("http") { return; }
    let Some(id) = webview.label().strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) else { return };
    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
        tab.url = url;
    }
    schedule_session_save(webview.app_handle());
}

#[tauri::command]
fn shield_cosmetic(url: String) -> blocker::Cosmetic {
    blocker::cosmetic(&url)
}

#[tauri::command]
fn shield_generic(classes: Vec<String>, ids: Vec<String>, exceptions: Vec<String>) -> Vec<String> {
    blocker::generic(classes, ids, exceptions)
}

#[tauri::command]
fn save_setting(app: tauri::AppHandle, state: tauri::State<'_, DbState>, key: String, value: String) -> Result<(), String> {
    {
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        ).map_err(|e| e.to_string())?;
    }
    if key == "snapshot_opacity_default" {
        if let Ok(pct) = value.trim().parse::<u32>() {
            set_bubble_default_opacity(pct);
            push_bubble_overlay(&app);
        }
    }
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

#[tauri::command]
fn save_sound_setting(app: tauri::AppHandle, state: tauri::State<'_, DbState>, key: String, value: String) -> Result<(), String> {
    {
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        ).map_err(|e| e.to_string())?;
    }
    let category = match key.as_str() {
        "click_sound_enabled" => Some("buttonClick"),
        "tab_click_sound_enabled" => Some("tabClick"),
        _ => None,
    };
    if let Some(category) = category {
        if let Some(chrome_wv) = chrome_wv(&app) {
            let js = format!(
                "window.__qbSetSoundPref && window.__qbSetSoundPref('{}', {});",
                category,
                value == "true"
            );
            chrome_wv.eval(&js).ok();
        }
    }
    Ok(())
}


#[cfg(not(webkit))]
#[tauri::command]
fn set_javascript_disabled(
    app: tauri::AppHandle,
    db_state: tauri::State<'_, DbState>,
    tab_state: tauri::State<'_, TabState>,
    disabled: bool,
) -> Result<(), String> {
    {
        let conn = db_state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('javascript_disabled', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![disabled.to_string()],
        ).map_err(|e| e.to_string())?;
    }

    let was_blocked: Vec<u32> = JS_BLOCKED_TABS.lock().unwrap_or_else(|e| e.into_inner()).clone();

    let tabs: Vec<(u32, String)> = {
        let tabs = tab_state.tabs.lock().unwrap();
        tabs.iter().map(|t| (t.id, t.url.clone())).collect()
    };
    for (id, url) in tabs {
        refresh_js_block(&app, id, qb_url_is_local(&url));
    }

    if !disabled {
        for id in was_blocked {
            if let Some(wv) = app.get_webview(&tab_label(id)) {
                wv.eval("location.reload();").ok();
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn save_chrome_theme(
    app: tauri::AppHandle,
    state: tauri::State<'_, DbState>,
    tabs: tauri::State<'_, TabState>,
    value: String,
) -> Result<(), String> {
    {
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('theme_chrome', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![value],
        ).map_err(|e| e.to_string())?;
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        let js = format!(
            "if(window.__qbApplyChromeTheme) window.__qbApplyChromeTheme({});",
            value
        );
        chrome_wv.eval(&js).ok();
    }

    let escaped = serde_json::to_string(&value).map_err(|e| e.to_string())?;
    let tab_js = format!(
        "if(window.__qbApplyChromeTheme) window.__qbApplyChromeTheme(JSON.parse({}));",
        escaped
    );
    let ids: Vec<u32> = tabs.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    for id in ids {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            wv.eval(&tab_js).ok();
        }
    }
    Ok(())
}

#[tauri::command]
fn apply_custom_css(app: tauri::AppHandle, state: tauri::State<'_, TabState>, css: String) -> Result<(), String> {
    let escaped = serde_json::to_string(&css).map_err(|e| e.to_string())?;
    let js = format!(
        "if(window.__qbApplyCustomCss) window.__qbApplyCustomCss({});",
        escaped
    );

    if let Some(chrome_wv) = chrome_wv(&app) {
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

#[tauri::command]
fn set_site_permission(
    state: tauri::State<'_, DbState>,
    origin: String,
    permission: String,
    decision: String,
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
fn get_boot_sound_path(app: tauri::AppHandle) -> Result<String, String> {
    app.path()
        .resolve("resources/boot.wav", tauri::path::BaseDirectory::Resource)
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_sound_path(app: tauri::AppHandle, name: String) -> Result<String, String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("invalid sound name: {}", name));
    }
    app.path()
        .resolve(format!("resources/sounds/{}.wav", name), tauri::path::BaseDirectory::Resource)
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn reorder_tabs(app: tauri::AppHandle, state: State<TabState>, order: Vec<u32>) {
    {
        let mut tabs = state.tabs.lock().unwrap();
        tabs.sort_by_key(|t| (!t.pinned, order.iter().position(|id| *id == t.id).unwrap_or(usize::MAX)));
    }
    schedule_session_save(&app);
}

#[tauri::command]
fn move_tab(app: tauri::AppHandle, state: State<TabState>, id: u32, direction: String) {
    {
        let mut tabs = state.tabs.lock().unwrap();
        let Some(pos) = tabs.iter().position(|t| t.id == id) else { return; };
        let pinned = tabs[pos].pinned;
        let target = match direction.as_str() {
            "left" => pos.checked_sub(1),
            "right" => if pos + 1 < tabs.len() { Some(pos + 1) } else { None },
            _ => None,
        };
        let Some(target) = target else { return; };
        if tabs[target].pinned != pinned { return; }
        tabs.swap(pos, target);
    }
    schedule_session_save(&app);
    if let Some(chrome_wv) = chrome_wv(&app) {
        let js = format!(
            "if (window.__qbMoveActiveTabByArrowKey) {{ window.__qbMoveActiveTabByArrowKey('{}'); }} else if (window.__qbRefreshTabs) {{ window.__qbRefreshTabs(); }}",
            direction
        );
        chrome_wv.eval(&js).ok();
    }
}

#[tauri::command]
async fn toggle_tab_pin(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<bool, String> {
    let new_pinned = {
        let mut tabs = state.tabs.lock().unwrap();
        let Some(tab) = tabs.iter_mut().find(|t| t.id == id) else { return Ok(false); };
        tab.pinned = !tab.pinned;
        let new_pinned = tab.pinned;
        if new_pinned {
            for other in tabs.iter_mut() {
                if other.id != id {
                    other.pinned = false;
                }
            }
        }
        tabs.sort_by_key(|t| !t.pinned);
        new_pinned
    };
    schedule_session_save(&app);
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(new_pinned)
}

#[tauri::command]
fn clear_site_permissions(state: tauri::State<'_, DbState>, origin: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute("DELETE FROM site_permissions WHERE origin = ?1", params![origin])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn resolve_password_save_prompt(
    app_handle: tauri::AppHandle,
    pending: tauri::State<'_, PendingPasswordSave>,
    action: String,
) -> Result<(), String> {
    let data = pending.inner().0.lock().unwrap().take();

    if let Some(win) = app_handle.get_webview_window("save-password-prompt") {
        let _ = win.close();
    }
    hide_chrome_prompt(&app_handle);

    let Some(data) = data else { return Ok(()) };
    let app2 = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        match action.as_str() {
            "save" => {
                let encrypted = encrypt_password(&data.password)?;
                let db = app2.state::<DbState>();
                let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
                conn.execute(
                    "INSERT INTO saved_passwords (origin, username, password) VALUES (?1, ?2, ?3)
                     ON CONFLICT(origin, username) DO UPDATE SET password = ?3, updated_at = CURRENT_TIMESTAMP",
                    params![data.origin, data.username, encrypted],
                ).map_err(|e| e.to_string())?;
            }
            "never" => {
                let db = app2.state::<DbState>();
                let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
                conn.execute(
                    "INSERT INTO password_save_blocklist (origin) VALUES (?1) ON CONFLICT(origin) DO NOTHING",
                    params![data.origin],
                ).map_err(|e| e.to_string())?;
            }
            _ => {}
        }
        Ok(())
    }).await.map_err(|e| e.to_string())?
}

#[cfg(not(webkit))]
#[tauri::command]
fn resolve_permission_prompt(_origin: String, _permission: String, _allowed: bool) -> Result<(), String> {
    Ok(())
}


#[cfg(not(webkit))]
#[tauri::command]
fn dismiss_permission_prompt() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
async fn stage_password_for_save(
    app_handle: tauri::AppHandle,
    origin: String,
    username: String,
    password: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        stage_password_for_save_impl(&app_handle, origin, username, password)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn recheck_pending_password_prompt(
    app_handle: tauri::AppHandle,
    pending: tauri::State<'_, PendingPasswordSave>,
) -> Result<(), String> {
    let snapshot = {
        let guard = pending.inner().0.lock().unwrap();
        guard.as_ref().map(|d| (d.origin.clone(), d.username.clone()))
    };
    if let Some((origin, username)) = snapshot {
        open_save_password_window(&app_handle, &origin, &username);
    }
    Ok(())
}

#[tauri::command]
fn index_page(state: State<'_, DbState>, title: String, url: String, content: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    if url.is_empty() || url.contains("home.html") || url.contains("error.html") || url.contains("search.html") || url.contains("ai.html") || url.starts_with("data:") {
        return Ok(());
    }
    conn.execute("DELETE FROM search_index WHERE url = ?1", params![url]).ok();
    conn.execute(
        "INSERT INTO search_index (title, url, content) VALUES (?1, ?2, ?3)",
        params![title, url, content],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn get_search_results(app: tauri::AppHandle, webview: tauri::Webview, state: tauri::State<'_, DbState>, http: tauri::State<'_, HttpState>, query: String, page: Option<u32>) -> Result<Vec<SearchResult>, String> {
    eprintln!(">>> QUARK_SEARCH get_search_results query={:?} page={:?} searxng={}", query, page, use_searxng(&app));
    if let Some(engine_url) = external_search_url(&app, &query) {
        eprintln!(">>> QUARK_SEARCH external engine configured, redirecting tab to {}", engine_url);
        let _ = webview.navigate(engine_url);
        return Ok(Vec::new());
    }

    let local_results: Vec<SearchResult> = {
        let conn = state.conn.lock().unwrap();
        let query_clean = query.replace("'", "''");
        let mut local = Vec::new();
        if !query_clean.trim().is_empty() {
    conn.execute(
        "DELETE FROM search_index WHERE url LIKE '%duckduckgo%' OR url LIKE '%google.com/search%' OR url LIKE '%search.mdosch%' OR url LIKE '%search.html?%' OR url LIKE '%ai.html%'",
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
    let mut web_results: Vec<SearchResult> = Vec::new();

    if use_searxng(&app) {
        let searx_base = searxng_base(&state.conn.lock().unwrap_or_else(|e| e.into_inner()));
        let searx_url = format!(
            "{}/search?q={}&format=json&categories=general&pageno={}",
            searx_base, encoded, page_num
        );

        let searx_resp = match client.get(&searx_url).send().await {
            Ok(r) => {
                eprintln!("SearXNG status: {}", r.status());
                r.text().await.map_err(|e| e.to_string())?
            },
            Err(e) => {
                eprintln!("SearXNG fetch error: {}", e);
                if let Some(engine_url) = external_search_url(&app, &query).or_else(|| ddg_web_url(&query)) {
                    eprintln!("SearXNG unreachable, redirecting tab to {}", engine_url);
                    let _ = webview.navigate(engine_url);
                    return Ok(Vec::new());
                }
                return Err(e.to_string());
            }
        };
        eprintln!("SearXNG resp preview: {:.300}", searx_resp);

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
    } else {
        match hidden_browser_web_search(&app, &query, page_num).await {
            Ok(r) => web_results = r,
            Err(e) => {
                eprintln!("Web search failed: {}", e);
                if e.contains("challenge") || e.contains("cooling down") {
                    if let Some((eng, u)) = blocked_engine_url(&query) {
                        eprintln!("{} is showing a CAPTCHA, opening {} in the tab", eng, u);
                        engine_unblock(eng);
                        let _ = webview.navigate(u);
                        return Ok(Vec::new());
                    }
                }
                return Err(e);
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    let mut all: Vec<SearchResult> = Vec::new();
    // Local index matches are not paged, so they only belong on page 1; on later pages they were repeated verbatim
    // (and filled the page whenever the web engine returned nothing), making every page look the same.
    let local_results = if page_num > 1 { Vec::new() } else { local_results };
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

        let body_content = if let (Some(s), Some(e)) = (
            html.to_lowercase().find("<body>"),
            html.to_lowercase().find("</body>")
        ) {
            html[s+6..e].to_string()
        } else {
            html.clone()
        };

        let escaped = body_content
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "");

        let js = format!(
            "document.body.innerHTML = '{}'; \
             if(window.__qbMain) window.__qbMain();",
            escaped
        );
        wv.eval(&js).map_err(|e| e.to_string())?;
    }
    Ok(())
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
    #[cfg(webkit)]
    let archive_url = format!("quark-archive://localhost/{}", encoded_url);
    #[cfg(not(webkit))]
    let archive_url = format!("http://quark-archive.localhost/{}", encoded_url);

    let active_tab_id = *tab_state.active.lock().unwrap();
    let label = format!("tab-{}", active_tab_id);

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

#[tauri::command]
async fn get_image_results(app: tauri::AppHandle, _webview: tauri::Webview, http: tauri::State<'_, HttpState>, db_state: tauri::State<'_, DbState>, query: String, page: Option<u32>) -> Result<Vec<ImageResult>, String> {
    let client = &http.client;

    let encoded = urlencoding::encode(&query);
    let page_num = page.unwrap_or(1).max(1);

    if !use_searxng(&app) {
        return match ddg_images_via_webview(&app, &query, page_num).await {
            Ok(r) => Ok(r),
            Err(e) => {
                eprintln!("DDG image fetch failed: {}", e);
                Err(e)
            }
        };
    }
    let searx_base = searxng_base(&db_state.conn.lock().unwrap_or_else(|e| e.into_inner()));
    let searx_url = format!(
        "{}/search?q={}&format=json&categories=images&pageno={}",
        searx_base, encoded, page_num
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
async fn get_news_results(http: tauri::State<'_, HttpState>, query: String) -> Result<Vec<NewsResult>, String> {
    if query.trim().is_empty() { return Ok(Vec::new()); }
    let url = format!(
        "https://news.google.com/rss/search?q={}&hl=en-US&gl=US&ceid=US:en",
        urlencoding::encode(&query)
    );
    let resp = http.client.get(&url)
        .header("User-Agent", TAB_FETCH_UA)
        .send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("News feed returned HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| e.to_string())?;

    let mut out: Vec<NewsResult> = Vec::new();
    for chunk in body.split("<item>").skip(1) {
        let item = chunk.split("</item>").next().unwrap_or(chunk);
        let link = match xml_tag_text(item, "link") {
            Some(l) if l.starts_with("http") => l,
            _ => continue,
        };
        let mut title = xml_tag_text(item, "title").unwrap_or_default();
        let source = xml_tag_text(item, "source").unwrap_or_default();
        if !source.is_empty() {
            let trimmed = title.strip_suffix(&format!(" - {}", source)).map(|t| t.to_string());
            if let Some(t) = trimmed { title = t; }
        }
        if title.is_empty() { continue; }
        out.push(NewsResult {
            title,
            url: link,
            source,
            published: xml_tag_text(item, "pubDate").unwrap_or_default(),
        });
        if out.len() >= 40 { break; }
    }
    Ok(out)
}

#[tauri::command]
async fn get_video_results(http: tauri::State<'_, HttpState>, query: String, next: Option<String>) -> Result<VideoPage, String> {
    const WANT: usize = 60;
    if query.trim().is_empty() {
        return Ok(VideoPage { videos: Vec::new(), next: None });
    }

    let mut out: Vec<VideoResult> = Vec::new();
    let mut state: Option<(String, String, String)> = None;

    match next.as_deref().filter(|s| !s.is_empty()) {
        Some(n) => {
            let mut parts = n.splitn(3, '\t');
            if let (Some(k), Some(v), Some(t)) = (parts.next(), parts.next(), parts.next()) {
                state = Some((k.to_string(), v.to_string(), t.to_string()));
            } else {
                return Ok(VideoPage { videos: Vec::new(), next: None });
            }
        }
        None => {
            let url = format!(
                "https://www.youtube.com/results?search_query={}&hl=en&gl=US",
                urlencoding::encode(&query)
            );
            let resp = http.client.get(&url)
                .header("User-Agent", TAB_FETCH_UA)
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Cookie", "CONSENT=YES+1; SOCS=CAI")
                .send().await.map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("YouTube returned HTTP {}", resp.status()));
            }
            let body = resp.text().await.map_err(|e| e.to_string())?;

            let marker = "var ytInitialData = ";
            let start = body.find(marker).ok_or("YouTube returned no result data")? + marker.len();
            let end = body[start..].find(";</script>").ok_or("YouTube result data was cut off")? + start;
            let json: serde_json::Value = serde_json::from_str(&body[start..end])
                .map_err(|e| format!("YouTube data not readable: {}", e))?;

            let sections = json["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"]["sectionListRenderer"]["contents"]
                .as_array().cloned().unwrap_or_default();
            let token = yt_collect_videos(&sections, &mut out, WANT);

            let between = |key: &str| -> Option<String> {
                let m = format!("\"{}\":\"", key);
                let s = body.find(&m)? + m.len();
                let e = body[s..].find('"')? + s;
                Some(body[s..e].to_string())
            };
            let api_key = between("INNERTUBE_API_KEY");
            let client_version = between("INNERTUBE_CONTEXT_CLIENT_VERSION")
                .unwrap_or_else(|| "2.20240101.00.00".to_string());
            if let (Some(k), Some(t)) = (api_key, token) {
                state = Some((k, client_version, t));
            }
        }
    }

    let mut tries = 0;
    while out.is_empty() && tries < 3 {
        let (key, ver, token) = match state.clone() {
            Some(s) => s,
            None => break,
        };
        tries += 1;
        let api_url = format!("https://www.youtube.com/youtubei/v1/search?key={}&prettyPrint=false", key);
        let payload = serde_json::json!({
            "context": { "client": {
                "clientName": "WEB",
                "clientVersion": ver,
                "hl": "en",
                "gl": "US"
            }},
            "continuation": token
        });
        let resp = match http.client.post(&api_url)
            .header("User-Agent", TAB_FETCH_UA)
            .header("Cookie", "CONSENT=YES+1; SOCS=CAI")
            .header("Origin", "https://www.youtube.com")
            .json(&payload)
            .send().await
        {
            Ok(r) if r.status().is_success() => r,
            _ => { state = None; break; }
        };
        let v: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => { state = None; break; }
        };
        let items = v["onResponseReceivedCommands"][0]["appendContinuationItemsAction"]["continuationItems"]
            .as_array().cloned().unwrap_or_default();
        if items.is_empty() { state = None; break; }
        let new_tok = yt_collect_videos(&items, &mut out, WANT);
        state = new_tok.map(|t| (key, ver, t));
    }

    Ok(VideoPage {
        videos: out,
        next: state.map(|(k, v, t)| format!("{}\t{}\t{}", k, v, t)),
    })
}

#[tauri::command]
async fn download_image(
    http: tauri::State<'_, HttpState>,
    db_state: tauri::State<'_, DbState>,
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

        url.rsplit('.')
            .next()
            .filter(|e| e.len() <= 4 && !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("jpg")
    };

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

    {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let conn = db_state.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO downloads (name, path, size, downloaded_at) VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP)
             ON CONFLICT(path) DO UPDATE SET size = excluded.size, downloaded_at = CURRENT_TIMESTAMP",
            params![name, path.to_string_lossy().to_string(), bytes.len() as i64],
        );
    }

    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
async fn get_favicon(state: tauri::State<'_, HttpState>, domain: String) -> Result<String, String> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty()
        || domain.len() > 253
        || !domain.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':')
    {
        return Err("invalid domain".into());
    }
    let cached = cache.lock().unwrap().get(&domain).cloned();
    if let Some(hit) = cached {
        return Ok(hit);
    }

    let url = format!("https://www.google.com/s2/favicons?sz=32&domain={}", domain);
    let resp = state.client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("favicon http {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.is_empty() || bytes.len() > 256 * 1024 {
        return Err("bad favicon size".into());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    cache.lock().unwrap().insert(domain, b64.clone());
    Ok(b64)
}

#[tauri::command]
async fn download_url(app: tauri::AppHandle, url: String, suggested_name: Option<String>) -> Result<(), String> {
    eprintln!("[QB_DEBUG] download_url command invoked: url={} suggested_name={:?}", url, suggested_name);
    let parsed = url::Url::parse(&url).map_err(|e| {
        eprintln!("[QB_DEBUG] download_url: URL parse failed: {}", e);
        e.to_string()
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        eprintln!("[QB_DEBUG] download_url: rejected non-http(s) scheme: {}", parsed.scheme());
        return Err("download_url only supports http/https".to_string());
    }

    let filename = suggested_name
        .as_deref()
        .map(sanitize_download_filename)
        .filter(|n| n != "download")
        .unwrap_or_else(|| derive_download_filename(&parsed));

    eprintln!("[QB_DEBUG] download_url: spawning start_download, filename={}", filename);
    tauri::async_runtime::spawn(start_download(app, url, filename));
    Ok(())
}

#[tauri::command]
async fn pause_download(dl_state: tauri::State<'_, DownloadManagerState>, id: i64) -> Result<(), String> {
    let handles = dl_state.handles.lock().unwrap();
    match handles.get(&id) {
        Some(h) => {
            h.stop.store(true, Ordering::SeqCst);
            Ok(())
        }
        None => Err("Download is not currently active".to_string()),
    }
}

#[tauri::command]
async fn cancel_download(
    dl_state: tauri::State<'_, DownloadManagerState>,
    db_state: tauri::State<'_, DbState>,
    id: i64,
) -> Result<(), String> {
    let active = {
        let handles = dl_state.handles.lock().unwrap();
        if let Some(h) = handles.get(&id) {
            h.cancel.store(true, Ordering::SeqCst);
            h.stop.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    if !active {
        let path: Option<String> = {
            let conn = db_state.conn.lock().unwrap();
            conn.query_row("SELECT path FROM downloads WHERE id = ?1", params![id], |row| row.get(0)).ok()
        };
        if let Some(p) = path {
            let _ = std::fs::remove_file(&p);
        }
        let conn = db_state.conn.lock().unwrap();
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn clear_download_entry(
    db_state: tauri::State<'_, DbState>,
    id: i64,
) -> Result<(), String> {

    let conn = db_state.conn.lock().unwrap();
    conn.execute("DELETE FROM downloads WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn resume_download(
    app: tauri::AppHandle,
    dl_state: tauri::State<'_, DownloadManagerState>,
    db_state: tauri::State<'_, DbState>,
    id: i64,
) -> Result<(), String> {
    if dl_state.handles.lock().unwrap().contains_key(&id) {
        return Ok(());
    }
    let (url, path, bytes_downloaded, status): (Option<String>, String, i64, String) = {
        let conn = db_state.conn.lock().unwrap();
        conn.query_row(
            "SELECT url, path, bytes_downloaded, status FROM downloads WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).map_err(|e| e.to_string())?
    };
    let url = url.ok_or_else(|| "This download has no source URL to resume from".to_string())?;
    if status != "paused" && status != "failed" {
        return Err("Download is not paused or failed".to_string());
    }
    let resume_from = if status == "failed" { 0u64 } else { bytes_downloaded as u64 };
    {
        let conn = db_state.conn.lock().unwrap();
        if resume_from == 0 {
            let _ = std::fs::remove_file(&path);
            let _ = conn.execute("UPDATE downloads SET bytes_downloaded = 0, total_bytes = NULL WHERE id = ?1", params![id]);
        }
        let _ = conn.execute("UPDATE downloads SET status = 'downloading' WHERE id = ?1", params![id]);
    }
    dl_state.handles.lock().unwrap().insert(id, DownloadHandle {
        stop: Arc::new(AtomicBool::new(false)),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    tauri::async_runtime::spawn(run_download(app, id, url, std::path::PathBuf::from(path), resume_from));
    Ok(())
}

#[tauri::command]
async fn list_recent_downloads(db_state: tauri::State<'_, DbState>) -> Result<Vec<DownloadItem>, String> {
    let conn = db_state.conn.lock().unwrap();
    let mut stmt = conn.prepare(
        "SELECT id, name, path, size, CAST(strftime('%s', downloaded_at) AS INTEGER), status, bytes_downloaded, total_bytes \
         FROM downloads ORDER BY downloaded_at DESC LIMIT 50"
    ).map_err(|e| e.to_string())?;

    let rows = stmt.query_map([], |row| {
        Ok(DownloadItem {
            id: row.get(0)?,
            name: row.get(1)?,
            path: row.get(2)?,
            size: row.get::<_, i64>(3)? as u64,
            modified_at: row.get(4)?,
            status: row.get(5)?,
            bytes_downloaded: row.get::<_, i64>(6)? as u64,
            total_bytes: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
        })
    }).map_err(|e| e.to_string())?;

    let mut items: Vec<DownloadItem> = Vec::new();
    for r in rows.flatten() {
        if std::path::Path::new(&r.path).exists() || r.status == "downloading" || r.status == "paused" {
            items.push(r);
        }
        if items.len() >= 15 {
            break;
        }
    }
    Ok(items)
}

#[tauri::command]
async fn open_download_item(path: String) -> Result<(), String> {
    open_path_with_os(&path)
}

#[tauri::command]
async fn open_downloads_folder() -> Result<(), String> {
    let downloads_dir = resolve_downloads_dir()?;
    open_path_with_os(&downloads_dir.to_string_lossy())
}

#[tauri::command]
async fn get_my_bubble(app: tauri::AppHandle, webview: tauri::Webview) -> Option<(u32, f64, f64, f64, f64)> {
    let id = webview.label().strip_prefix("tab-")?.parse::<u32>().ok()?;
    compute_bubble_rects(&app)
        .into_iter()
        .find(|(bid, ..)| *bid == id)
        .or_else(|| compute_bubble_rects_all(&app).into_iter().find(|(bid, ..)| *bid == id))
        .map(|(_, x, y, w, h)| (id, x, y, w, h))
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

    let candidate_models = free_models(client, &api_key).await;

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
            if answer.trim_start().starts_with("User Safety") {
                errors.push(format!("{}: returned safety-classifier output, skipped", model));
                continue;
            }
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

    let candidate_models = free_models(client, &api_key).await;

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
            if answer.trim_start().starts_with("User Safety") {
                errors.push(format!("{}: returned safety-classifier output, skipped", model));
                continue;
            }
            return Ok(answer.to_string());
        }
        errors.push(format!("{}: unexpected response shape: {}", model, resp));
    }

    Err(format!("All fallback models failed:\n{}", errors.join("\n")))
}

#[tauri::command]
async fn raise_chrome_overlay(app: tauri::AppHandle) -> Result<(), String> {
    raise_chrome_overlay_now(&app).await;
    Ok(())
}

#[tauri::command]
async fn focus_me(app: tauri::AppHandle, webview: tauri::Webview) {
    let label = webview.label().to_string();
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(wv) = app2.get_webview(&label) {
            let skip_native = label == "system-monitor"
                && app2.get_webview_window("system-monitor").and_then(|w| w.is_focused().ok()).unwrap_or(false);
            let r = if skip_native { Ok(()) } else { wv.set_focus() };
            eprintln!(">>> QUARK_FOCUS: focus_me label={} ok={}", label, r.is_ok());
            if qb_is_secondary_webview(&app2, &label) {
                qb_cef_focus(&wv);
            }
        }
    });
}

#[tauri::command]
async fn dispatch_shortcut(webview: tauri::Webview, id: String) -> Result<(), String> {
    let app = webview.app_handle().clone();
    follow_input_window(&app, &webview);

    match id.as_str() {
        "focusAddressBar" => {
            focus_address_bar(&app).await;
            return Ok(());
        }
        "find" | "shortcutModal" | "elementPicker" => {

            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            wake_tab_if_frozen(&app, &state, active);
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                let diag = r#"(function(){ var id = '__ID__'; function log(m){ try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: m }).catch(function(){}); } catch (e) {} } try { var t = typeof window.__qbOverlay; log('QB_OVERLAY id=' + id + ' typeof=' + t + ' top=' + (window.top === window.self) + ' ready=' + document.readyState + ' url=' + location.href); if (t === 'function') window.__qbOverlay(id); } catch (e) { log('QB_OVERLAY threw ' + e); } })();"#.replace("__ID__", &id);
                wv.eval(&diag).ok();
                let _ = wv.set_focus();
            }
            return Ok(());
        }
        "escape" => {

            if let Some(chrome_wv) = chrome_wv(&app) {
                chrome_wv.eval("window.__qbShortcut && window.__qbShortcut('escape');").ok();
                raise_gtk_widget(&chrome_wv);
            }

            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                wv.eval("window.__qbOverlay && window.__qbOverlay('escape');").ok();
                wv.eval("window.__qbTabOverview && window.__qbTabOverview.hide();").ok();
            }
            let _ = webview.set_focus();
            return Ok(());
        }
        "tabOverview" => {
            toggle_tab_overview(&app, &webview).await;
            return Ok(());
        }
        "toggleChromeBar" => {

            let cv = app.state::<ChromeVisibility>();
            let new_val = !cv.manually_hidden.load(Ordering::SeqCst);
            cv.manually_hidden.store(new_val, Ordering::SeqCst);
            apply_chrome_hidden_state(&app);
            let _ = webview.set_focus();
            return Ok(());
        }
        "toggleDevtools" => {

            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                if wv.is_devtools_open() {
                    wv.close_devtools();
                } else {
                    wv.open_devtools();
                }
            }
            let _ = webview.set_focus();
            return Ok(());
        }
             "tabSets" => {
            let state = app.state::<TabState>();
            let _ = toggle_tab_sets_panel(app.clone(), state);
        }
        _ => {}
    }

    if let Some(idx_str) = id.strip_prefix("switchTab:") {
    if let Ok(idx) = idx_str.parse::<usize>() {
        let state = app.state::<TabState>();
        let minimized_ids: Vec<u32> = app.state::<MinimizedTabs>().0.lock().unwrap().clone();
        let target_id = state.tabs.lock().unwrap().iter()
            .filter(|t| !minimized_ids.contains(&t.id))
            .nth(idx)
            .map(|t| t.id);
        if let Some(target_id) = target_id {
            let _ = switch_tab(app.clone(), state, target_id).await;
        }
    }
        if let Some(chrome_wv) = chrome_wv(&app) {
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
            if let Some(chrome_wv) = chrome_wv(&app) {
                chrome_wv.eval("window.__qbShortcut && window.__qbShortcut('closeTab');").ok();
            }
        }
        "reopenTab" => {
            let state = app.state::<TabState>();
            let _ = reopen_tab(app.clone(), state).await;
        }
        "pinTab" => {
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let _ = toggle_tab_pin(app.clone(), state, active).await;
        }
        "duplicateTab" => {
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let _ = duplicate_tab(app.clone(), state, active).await;
        }
        "reload" => {
            let state = app.state::<TabState>();
            let _ = reload_tab(app.clone(), state).await;
        }
        "zoomIn" | "zoomOut" | "zoomReset" => {
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let new_zoom = {
                let mut tabs = state.tabs.lock().unwrap();
                if let Some(tab) = tabs.iter_mut().find(|t| t.id == active) {
                    tab.zoom = match id.as_str() {
                        "zoomIn" => (tab.zoom + ZOOM_STEP).min(ZOOM_MAX),
                        "zoomOut" => (tab.zoom - ZOOM_STEP).max(ZOOM_MIN),
                        _ => 1.0,
                    };

                    tab.zoom = (tab.zoom * 100.0).round() / 100.0;
                    Some(tab.zoom)
                } else {
                    None
                }
            };
            if let Some(zoom) = new_zoom {
                apply_and_push_zoom(&app, active, zoom);
            }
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
            let tabs: Vec<Tab> = tab_state.tabs.lock().unwrap().clone();
            let active = *tab_state.active.lock().unwrap();
            let msg = if let Some(tab) = tabs.iter().find(|t| t.id == active) {
                let bookmark_state = app.state::<CoreBookmarkState>();
                add_bookmark(app.clone(), tab.title.clone(), tab.url.clone(), bookmark_state);
                "\u{2605} Bookmarked"
            } else {
                "Failed to bookmark"
            };

            if let Some(chrome_wv) = chrome_wv(&app) {
                chrome_wv.eval(&format!("window.flashShortcutToast && window.flashShortcutToast('{}');", msg)).ok();
            }

            let active_id = active;
            if let Some(wv) = app.get_webview(&tab_label(active_id)) {
                wv.eval("window.__qbSidebar && window.__qbSidebar.open('bookmarks');").ok();
                wv.eval("window.__qbToast && window.__qbToast('Bookmarked', 'success');").ok();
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
        "moveTabLeft" | "moveTabRight" => {
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let direction = if id == "moveTabLeft" { "left" } else { "right" };
            move_tab(app.clone(), state, active, direction.to_string());
        }
        "minimizeTab" => {
            if mini_shortcut_ready() {
                let state = app.state::<TabState>();
                let minimized = app.state::<MinimizedTabs>();
                let active = *state.active.lock().unwrap();
                let _ = minimize_tab(app.clone(), state, minimized, active).await;
            }
        }
        "restoreMinimizedTab" => {
            if mini_shortcut_ready() {
                let state = app.state::<TabState>();
                let minimized = app.state::<MinimizedTabs>();
                let last_id = minimized.0.lock().unwrap().last().copied();
                if let Some(last_id) = last_id {
                    let _ = restore_minimized_tab(app.clone(), state, minimized, last_id, None).await;
                }
            }
        }
        "toggleSystemMonitor" => {
            let _ = open_system_monitor_window(app.clone());
        }
        _ => {}
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        raise_gtk_widget(&chrome_wv);
    }
    refocus_after_shortcut(&app, webview.label(), &id);
    Ok(())
}

#[tauri::command]
fn report_scroll(webview: tauri::Webview, x: f64, y: f64) {
    let Some(id) = tab_id_of(&webview) else { return };
    if x.is_finite() && y.is_finite() {
        scroll_pos().lock().unwrap_or_else(|e| e.into_inner()).insert(id, (x.max(0.0), y.max(0.0)));
    }
}

#[tauri::command]
async fn save_tab_set(app: tauri::AppHandle, name: String) -> Result<i64, String> {
    let tabs = snapshot_current_tabs(&app).await;
    if tabs.is_empty() { return Err("no tabs to save".into()); }
    let json = serde_json::to_string(&tabs).map_err(|e| e.to_string())?;
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut name = name.trim().to_string();
    if name.is_empty() {
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM tab_sets", [], |r| r.get(0)).unwrap_or(0);
        name = format!("Set {}", n + 1);
    }
    conn.execute("INSERT INTO tab_sets (name, tabs) VALUES (?1, ?2)", params![name, json])
        .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

#[tauri::command]
async fn update_tab_set(app: tauri::AppHandle, id: i64) -> Result<(), String> {
    let tabs = snapshot_current_tabs(&app).await;
    if tabs.is_empty() { return Err("no tabs to save".into()); }
    let json = serde_json::to_string(&tabs).map_err(|e| e.to_string())?;
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute("UPDATE tab_sets SET tabs = ?1 WHERE id = ?2", params![json, id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn list_tab_sets(db: State<'_, DbState>) -> Result<Vec<TabSetInfo>, String> {
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = conn
        .prepare("SELECT id, name, tabs, created_at FROM tab_sets ORDER BY id ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
    }).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (id, name, tabs_json, created_at) in rows.flatten() {
        let tabs: Vec<TabSetTab> = serde_json::from_str(&tabs_json).unwrap_or_default();
        out.push(TabSetInfo { id, name, created_at, tabs });
    }
    Ok(out)
}

#[tauri::command]
fn rename_tab_set(db: State<'_, DbState>, id: i64, name: String) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() { return Ok(()); }
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute("UPDATE tab_sets SET name = ?1 WHERE id = ?2", params![name, id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn delete_tab_set(db: State<'_, DbState>, id: i64) -> Result<(), String> {
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute("DELETE FROM tab_sets WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn apply_tab_set(app: tauri::AppHandle, state: State<'_, TabState>, id: i64) -> Result<(), String> {
    let items: Vec<TabSetTab> = {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        let json: String = conn
            .query_row("SELECT tabs FROM tab_sets WHERE id = ?1", params![id], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        serde_json::from_str(&json).map_err(|e| e.to_string())?
    };
    if items.is_empty() { return Err("this set is empty".into()); }
    apply_tab_items(app, state, items).await
}

#[tauri::command]
async fn restore_previous_session(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let json: String = {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row("SELECT value FROM settings WHERE key = 'previous_session'", [], |r| r.get(0))
            .map_err(|_| "no previous session saved".to_string())?
    };
    let saved: Vec<SessionTab> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let items: Vec<TabSetTab> = saved
        .into_iter()
        .filter(|t| t.url.starts_with("http://") || t.url.starts_with("https://"))
        .map(|t| TabSetTab { url: t.url, title: t.title, pinned: t.pinned, muted: t.muted, active: t.active, sx: 0.0, sy: 0.0 })
        .collect();
    if items.is_empty() { return Err("no previous session saved".into()); }
    apply_tab_items(app, state, items).await
}

#[tauri::command]
fn toggle_tab_sets_panel(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    let font_js = QB_PROMPT_FONT_JS.replace("__B64__", DM_SANS_LATIN_B64.trim());
    let js = format!("try {{\n{}\n{}\nwindow.__qbTabSets && window.__qbTabSets.toggle();\n}} catch (e) {{}}", font_js, QB_TABSETS_UI_JS);
    qb_eval_on_main(&app, &tab_label(active), js);
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(wv) = app2.get_webview(&tab_label(active)) { let _ = wv.set_focus(); }
    });
    Ok(())
}
