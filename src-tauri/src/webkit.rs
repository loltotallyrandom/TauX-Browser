// WebKitGTK-only code, moved out of lib.rs and commands.rs.
// Pulled in with #[cfg(webkit)] include!("webkit.rs"); in lib.rs, so it is only parsed on webkit builds.

// ---- moved from lib.rs ----

trait PlatformWebviewCompat {
    fn inner(&self) -> webkit2gtk::WebView;
}

impl<R: tauri::Runtime> PlatformWebviewCompat for tauri::webview::PlatformWebview<R> {
    fn inner(&self) -> webkit2gtk::WebView {
        self.downcast_ref::<tauri_runtime_wry::Webview>()
            .expect("Quark requires the wry runtime")
            .inner()
    }
}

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

mod login_popup;

fn apply_network_blocking(_app: &tauri::AppHandle, _id: u32, _skip: bool) {}

const DEVTOOLS_MIN_HEIGHT: f64 = 120.0;

const DEVTOOLS_DEFAULT_HEIGHT: f64 = 300.0;

struct AudioDebounceState(Mutex<HashMap<u32, webkit2gtk::glib::SourceId>>);

pub struct MainThreadOnly<T>(T);

unsafe impl<T> Send for MainThreadOnly<T> {}

unsafe impl<T> Sync for MainThreadOnly<T> {}

pub struct PendingPermissionRequest(pub Mutex<Option<MainThreadOnly<webkit2gtk::PermissionRequest>>>);

pub struct CachedWebContext(pub Mutex<Option<MainThreadOnly<webkit2gtk::WebContext>>>);

pub struct LinuxFixedContainer(pub Mutex<Option<MainThreadOnly<gtk::Fixed>>>);

pub struct ActiveDevtoolsWidget(pub Mutex<Option<MainThreadOnly<gtk::Widget>>>);

pub struct DevtoolsOwner(pub Mutex<Option<(u32, f64)>>);

fn qb_cef_unhide(_wv: &tauri::Webview) {}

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

fn reflow_after_devtools_change(app: &tauri::AppHandle) {
    let Some(window) = cur_window(&app) else { return; };
    let Ok(physical) = window.inner_size() else { return; };
    let state = app.state::<TabState>();
    resize_all_tabs(app, &state, physical);
}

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

fn clear_devtools_if_owner(app: &tauri::AppHandle, id: u32) {
    let owned = app.try_state::<DevtoolsOwner>()
        .map(|o| o.0.lock().unwrap().map(|(oid, _)| oid == id).unwrap_or(false))
        .unwrap_or(false);
    if owned {
        clear_active_devtools_widget(app);
    }
}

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

fn nudge_tab_repaint(_app: &tauri::AppHandle, _id: u32) {}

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

#[tauri::command]
fn site_perm_clear(app: tauri::AppHandle, origin: String) -> Result<(), String> {
    qb_perm_db_clear(&app, &origin);
    Ok(())
}

#[tauri::command]
async fn site_menu_clear_site_data(_app: tauri::AppHandle) -> Result<(), String> { Ok(()) }

#[tauri::command]
async fn site_menu_delete_cookie(_app: tauri::AppHandle, _name: String, _domain: String, _path: String) -> Result<(), String> { Ok(()) }

#[tauri::command]
async fn site_menu_cookies(_app: tauri::AppHandle) -> SiteCookieReport { SiteCookieReport { cookies: Vec::new(), tracking: false } }

#[tauri::command]
async fn site_menu_clear_cookies(_app: tauri::AppHandle) -> Result<usize, String> { Ok(0) }

#[tauri::command]
async fn site_menu_set_cookie_tracking(_app: tauri::AppHandle, _enabled: bool) -> Result<(), String> { Ok(()) }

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

fn set_native_mute(wv: &tauri::Webview, muted: bool) {
    let _ = wv.with_webview(move |w| {
        use webkit2gtk::WebViewExt as _;
        w.inner().set_is_muted(muted);
    });
}

fn purge_tab_memory(_app: &tauri::AppHandle, _id: u32) {}

fn pin_bar_pid_soon(_app: tauri::AppHandle) {}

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

struct SendGdkWindowPtr(*mut gtk::gdk::ffi::GdkWindow);

unsafe impl Send for SendGdkWindowPtr {}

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

fn schedule_renderer_recycle_check(_app: &tauri::AppHandle) {}

fn start_renderer_recycle_monitor(_app: &tauri::AppHandle) {}

fn recycle_now(_app: &tauri::AppHandle) {}

fn check_native_error_page(_app: &tauri::AppHandle, _id: u32) {}

fn request_snapshot(app: &tauri::AppHandle, id: u32) {
    if bubble_is_dragging(id) { return; }
    bubble_mask_for_snapshot(app, id, true);
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.eval("window.__qbSnap && window.__qbSnap();").ok();
    }
}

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

const RECYCLE_AT_MB_DEFAULT: u64 = 700;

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

struct QbFilterRt {
    started: bool,
    unavailable: bool,
    store: *mut std::ffi::c_void,
    filter: *mut std::ffi::c_void,
    pending: Vec<webkit2gtk::UserContentManager>,
}

struct QbFilterJob {
    identifier: std::ffi::CString,
    json_path: std::ffi::CString,
}

fn qb_filter_add_to(ucm: &webkit2gtk::UserContentManager, filter: *mut std::ffi::c_void) {
    use webkit2gtk::glib::object::ObjectType;
    unsafe {
        qb_filter_ffi::webkit_user_content_manager_add_filter(
            ucm.as_ptr() as *mut std::ffi::c_void,
            filter,
        );
    }
}

fn qb_filter_ready(filter: *mut std::ffi::c_void) {
    QB_FILTER.with(|rt| {
        let mut rt = rt.borrow_mut();
        rt.filter = filter;
        let pending = std::mem::take(&mut rt.pending);
        for ucm in &pending { qb_filter_add_to(ucm, filter); }
    });
    eprintln!(">>> QUARK_BLOCK: content filter ready and attached");
}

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

unsafe extern "C" fn qb_filter_on_save(
    src: *mut std::ffi::c_void, res: *mut std::ffi::c_void, data: *mut std::ffi::c_void,
) {
    drop(Box::from_raw(data as *mut QbFilterJob));
    let mut err: *mut qb_filter_ffi::GError = std::ptr::null_mut();
    let filter = qb_filter_ffi::webkit_user_content_filter_store_save_from_file_finish(src, res, &mut err);
    if filter.is_null() { qb_filter_failed("compiling easylist.json", err); } else { qb_filter_ready(filter); }
}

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

static CB_ATTACHED: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();

fn cb_attached() -> &'static Mutex<std::collections::HashSet<u32>> {
    CB_ATTACHED.get_or_init(Default::default)
}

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

// ---- moved from commands.rs ----

fn qb_cef_focus(_wv: &tauri::Webview) {}

#[tauri::command]
fn toggle_maximize_native(app: tauri::AppHandle) -> Result<bool, String> {
    use gtk::prelude::*;
    use webkit2gtk::glib::Cast;

    let Some(wv) = chrome_wv(&app) else {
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

#[tauri::command]
fn start_resize_native(app: tauri::AppHandle, state: State<'_, TabState>, direction: String) -> Result<(), String> {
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

    let Some(wv) = chrome_wv(&app) else {
        return Err("start_resize_native: chrome webview not found".into());
    };

    let scale = cur_window(&app)
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let floor_physical = tauri::PhysicalSize::new(
        (QB_MAIN_WINDOW_MIN_W * scale) as u32,
        (QB_MAIN_WINDOW_MIN_H * scale) as u32,
    );
    resize_all_tabs(&app, &state, floor_physical);
    resize_chrome_webview(&app, floor_physical);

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

            if window.is_maximized() {
                window.unmaximize();
            }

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

#[tauri::command]
fn grab_chrome_pointer(app: tauri::AppHandle) -> Result<(), String> {
    use gtk::prelude::*;

    let Some(wv) = chrome_wv(&app) else {
        return Err("grab_chrome_pointer: chrome webview not found".into());
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let posted = wv.with_webview(move |platform_webview| {
        let widget = platform_webview.inner();
        let result = (|| -> Option<()> {
            let gdk_window = widget.window()?;
            let display = gdk_window.display();
            let seat = display.default_seat()?;
            seat.grab(
                &gdk_window,
                gtk::gdk::SeatCapabilities::POINTER,
                false,
                None,
                None,
                None,
            );
            Some(())
        })();
        let _ = tx.send(result.is_some());
    });

    if posted.is_err() {
        return Err("grab_chrome_pointer: with_webview call failed to post".into());
    }

    match rx.recv_timeout(std::time::Duration::from_millis(500)) {
        Ok(true) => Ok(()),
        Ok(false) => Err("grab_chrome_pointer: gdk_window/seat lookup failed".into()),
        Err(_) => Err("grab_chrome_pointer: timed out waiting for GTK main loop".into()),
    }
}

#[tauri::command]
fn ungrab_chrome_pointer(app: tauri::AppHandle) -> Result<(), String> {
    use gtk::prelude::*;

    let Some(wv) = chrome_wv(&app) else {
        return Ok(());
    };

    let _ = wv.with_webview(move |platform_webview| {
        let widget = platform_webview.inner();
        if let Some(gdk_window) = widget.window() {
            let display = gdk_window.display();
            if let Some(seat) = display.default_seat() {
                seat.ungrab();
            }
        }
    });

    Ok(())
}

#[tauri::command]
fn set_javascript_disabled(app: tauri::AppHandle, db_state: tauri::State<'_, DbState>, tab_state: tauri::State<'_, TabState>, disabled: bool) -> Result<(), String> {
    {
        let conn = db_state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('javascript_disabled', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![disabled.to_string()],
        ).map_err(|e| e.to_string())?;
    }

    let tabs: Vec<(u32, String)> = {
        let tabs = tab_state.tabs.lock().unwrap();
        tabs.iter().map(|t| (t.id, t.url.clone())).collect()
    };

    for (id, url) in tabs {
        let is_local_page = url == "home.html"
            || url == "error.html"
            || url == "settings.html"
            || url.starts_with("search.html")
            || url.starts_with("ai.html")
            || url.starts_with("passwords.html");

        let effective_disabled = disabled && !is_local_page;

        if let Some(wv) = app.get_webview(&tab_label(id)) {
            let app_for_block = app.clone();
            let _ = wv.with_webview(move |webview| {
                let wk_webview = webview.inner();
                apply_script_block(&app_for_block, id, &wk_webview, effective_disabled);
                eprintln!(">>> QUARK_JS: tab {} site_scripts_blocked={} (live toggle)", id, effective_disabled);
            });
        }
    }

    Ok(())
}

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
    hide_chrome_prompt(&app_handle);

    Ok(())
}
