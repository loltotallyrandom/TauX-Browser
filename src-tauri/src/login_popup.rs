use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use tauri::Manager;
use webkit2gtk::{
    NavigationType, URIRequestExt, UserContentInjectedFrames, UserContentManager,
    UserContentManagerExt, UserScript, UserScriptInjectionTime, WebView, WebViewExt,
};

const POPUP_DEFAULT_W: i32 = 520;
const POPUP_DEFAULT_H: i32 = 700;

const REQUIRE_USER_GESTURE: bool = true;

const PASSWORD_CAPTURE_JS: &str = r##"
(function() {
    console.log('[QB_POPUP_PW_DEBUG] script loaded, href=' + location.href);

    function qbOrigin() {
        try { return new URL(location.href).origin; } catch (e) { return location.href; }
    }
    function qbFindUserField(pw) {
        const scope = pw.form || document;
        return scope.querySelector('input[type="email"], input[type="text"]:not([type="password"])');
    }
    function qbSendState(pw) {
        const password = pw.value;
        // Don't overwrite a real, already-captured candidate with an empty
        // field - e.g. a page that clears the password input right before
        // navigating away/closing.
        if (!password) return;
        const userField = qbFindUserField(pw);
        const candidate = { origin: qbOrigin(), username: userField ? userField.value : '', password };
        if (!window.webkit || !window.webkit.messageHandlers || !window.webkit.messageHandlers.qbPwBridge) return;
        window.webkit.messageHandlers.qbPwBridge.postMessage(JSON.stringify(candidate));
    }

    // ---- Autofill dropdown (mirrors the tab-side one, ported to the
    // postMessage/run_javascript bridge since this popup has no
    // window.__TAURI__) ----
    let qbFillDropdown = null;
    let qbFillDropdownFor = null;
    let qbPendingFillTarget = null; // { pwField, userField } awaiting __qbApplyCreds

    function qbRemoveFillDropdown() {
        if (qbFillDropdown) { qbFillDropdown.remove(); qbFillDropdown = null; qbFillDropdownFor = null; }
    }

    function qbSetNativeValue(el, value) {
        const proto = el.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
        const desc = Object.getOwnPropertyDescriptor(proto, 'value');
        if (desc && desc.set) { desc.set.call(el, value); } else { el.value = value; }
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
            font: 13px -apple-system, sans-serif; overflow: hidden;
        `;
        creds.forEach(cred => {
            const row = document.createElement('div');
            row.style.cssText = `
                display: flex; align-items: center; gap: 8px;
                padding: 9px 12px; cursor: pointer;
                border-bottom: 1px solid #1e1e1e;
            `;
            const icon = document.createElement('span');
            icon.textContent = '\u{1F511}'; // key emoji - no trusted-HTML helper ported here, keep it plain
            const text = document.createElement('span');
            text.textContent = cred.username || '(no username)';
            text.style.cssText = 'overflow: hidden; text-overflow: ellipsis; white-space: nowrap;';
            row.appendChild(icon);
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

    // Rust calls this once it's fetched the saved credentials for the
    // current origin, in response to the qbPwRequest message posted below.
    window.__qbApplyCreds = function(creds) {
        console.log('[QB_POPUP_PW_DEBUG] __qbApplyCreds called, creds.length=' + (creds ? creds.length : 'null') + ' pendingTarget=' + !!qbPendingFillTarget);
        if (!qbPendingFillTarget || !creds || !creds.length) return;
        const { field, pwField, userField } = qbPendingFillTarget;
        qbShowFillDropdown(field, pwField, userField, creds);
    };

    function qbMaybeShowFillDropdown(field) {
        console.log('[QB_POPUP_PW_DEBUG] qbMaybeShowFillDropdown called, has qbPwRequest handler=' + !!(window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.qbPwRequest));
        if (!window.webkit || !window.webkit.messageHandlers || !window.webkit.messageHandlers.qbPwRequest) return;
        const pwField = field.type === 'password'
            ? field
            : (field.form ? field.form.querySelector('input[type="password"]') : document.querySelector('input[type="password"]'));
        const userField = pwField ? qbFindUserField(pwField) : field;
        qbPendingFillTarget = { field, pwField, userField };
        console.log('[QB_POPUP_PW_DEBUG] posting qbPwRequest for origin=' + qbOrigin());
        window.webkit.messageHandlers.qbPwRequest.postMessage(qbOrigin());
    }

    document.addEventListener('focusin', (e) => {
        const t = e.target;
        if (!t || t.tagName !== 'INPUT') return;
        if (t.type !== 'password' && t.type !== 'email' && t.type !== 'text') return;
        const scope = t.form || document;
        const hasPw = t.type === 'password' || !!scope.querySelector('input[type="password"]');
        const looksLikeUsername = t.type !== 'password' && (
            (t.autocomplete && /username/i.test(t.autocomplete)) ||
            t.type === 'email' ||
            /email|user(name)?|identifier|login/i.test(t.name || '') ||
            /email|user(name)?|identifier|login/i.test(t.id || '')
        );
        console.log('[QB_POPUP_PW_DEBUG] focusin on <input type=' + t.type + '>, hasPw=' + hasPw + ' looksLikeUsername=' + looksLikeUsername);
        if (!hasPw && !looksLikeUsername) return;
        qbMaybeShowFillDropdown(t);
    });

    // Backstop: many login pages (Google's included) auto-focus the
    // email/username field the instant the page loads, before the user
    // ever clicks - focusin only fires on an actual focus transition, so
    // that first click never generates one. Polling document.activeElement
    // catches that case the same way.
    let qbLastPolledActive = null;
    setInterval(() => {
        const t = document.activeElement;
        if (!t || t === qbLastPolledActive || t.tagName !== 'INPUT') { qbLastPolledActive = t; return; }
        qbLastPolledActive = t;
        if (t.type !== 'password' && t.type !== 'email' && t.type !== 'text') return;
        const scope = t.form || document;
        const hasPw = t.type === 'password' || !!scope.querySelector('input[type="password"]');
        const looksLikeUsername = t.type !== 'password' && (
            (t.autocomplete && /username/i.test(t.autocomplete)) ||
            t.type === 'email' ||
            /email|user(name)?|identifier|login/i.test(t.name || '') ||
            /email|user(name)?|identifier|login/i.test(t.id || '')
        );
        console.log('[QB_POPUP_PW_DEBUG] activeElement poll caught <input type=' + t.type + ' name=' + t.name + ' id=' + t.id + '>, hasPw=' + hasPw + ' looksLikeUsername=' + looksLikeUsername);
        if (!hasPw && !looksLikeUsername) return;
        qbMaybeShowFillDropdown(t);
    }, 400);

    document.addEventListener('mousedown', (e) => {
        if (qbFillDropdown && !qbFillDropdown.contains(e.target) && e.target !== qbFillDropdownFor) {
            qbRemoveFillDropdown();
        }
    }, true);

    window.addEventListener('scroll', qbRemoveFillDropdown, true);
    window.addEventListener('resize', qbRemoveFillDropdown);

    function qbHookForms() {
        document.querySelectorAll('input[type="password"]').forEach(pw => {
            if (pw.__qbHooked) return;
            pw.__qbHooked = true;

            let qbDebounce = null;
            const qbScheduleSend = () => {
                clearTimeout(qbDebounce);
                qbDebounce = setTimeout(() => qbSendState(pw), 200);
            };
            pw.addEventListener('input', qbScheduleSend);
            // Autofill / password-manager fills sometimes set .value
            // without firing 'input' - 'change' catches those too.
            pw.addEventListener('change', () => qbSendState(pw));
        });
    }
    qbHookForms();
    new MutationObserver(qbHookForms).observe(document.documentElement, { childList: true, subtree: true });
})();
"##;

/// Opens `uri` as a real tab via the same `new_tab` command Ctrl+T uses.
/// Spawned off the GTK handler so tab creation can't re-enter or block
/// WebKit's `create` signal.
fn open_in_new_tab(app_handle: &tauri::AppHandle, uri: String) {
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let state = app_handle.state::<crate::TabState>();
        if let Err(e) = crate::new_tab(app_handle.clone(), state, Some(uri)).await {
            eprintln!(">>> QUARK_POPUP: open_in_new_tab failed: {}", e);
        }
    });
}

/// True only for things that genuinely look like a sign-in / OAuth popup.
/// Everything else that asks for a new window is a normal new tab.
fn looks_like_auth_popup(uri: &str) -> bool {
    let Ok(u) = url::Url::parse(uri) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let path = u.path().to_ascii_lowercase();
    let query = u.query().unwrap_or("").to_ascii_lowercase();

    // Strongest signal: OAuth/OIDC request parameters.
    if query.contains("client_id=") || query.contains("redirect_uri=") || query.contains("response_type=") {
        return true;
    }

    const AUTH_HOSTS: &[&str] = &[
        "accounts.google.com",
        "login.microsoftonline.com",
        "login.live.com",
        "appleid.apple.com",
        "id.twitch.tv",
    ];
    if AUTH_HOSTS.iter().any(|h| host == *h) {
        return true;
    }
    if ["login.", "auth.", "accounts.", "signin.", "sso.", "id."]
        .iter()
        .any(|p| host.starts_with(p))
    {
        return true;
    }

    ["/oauth", "/authorize", "/login", "/signin", "/sign-in", "/sso", "/saml"]
        .iter()
        .any(|seg| path.contains(seg))
}

fn origin_of(uri: &str) -> String {
    url::Url::parse(uri)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o != "null")
        .unwrap_or_else(|| {
            if uri.is_empty() {
                "about:blank".to_string()
            } else {
                uri.to_string()
            }
        })
}

#[derive(Clone, serde::Deserialize)]
struct BridgeMsg {
    origin: String,
    username: String,
    password: String,
}

fn flush_pending_candidate(
    pending: &Rc<RefCell<Option<BridgeMsg>>>,
    app_handle: &tauri::AppHandle,
    reason: &str,
) {
    let Some(msg) = pending.borrow_mut().take() else {
        return;
    };
    eprintln!(
        ">>> QUARK_POPUP_PW: saving candidate on {} origin={} username={}",
        reason, msg.origin, msg.username
    );
    if let Err(e) = crate::stage_password_for_save_impl(
        app_handle,
        msg.origin,
        msg.username,
        msg.password,
    ) {
        eprintln!(">>> QUARK_POPUP_PW: stage_password_for_save_impl failed: {}", e);
    }
}

pub fn install(opener: &WebView, app_handle: tauri::AppHandle) {
    opener.connect_create(move |opener, action| {
        let action = action.clone();
        let uri = action
            .request()
            .and_then(|r| r.uri())
            .map(|u| u.to_string())
            .unwrap_or_default();
        let user_gesture = action.is_user_gesture();

        eprintln!(
            ">>> QUARK_POPUP: create requested uri={:?} user_gesture={}",
            uri, user_gesture
        );

        let web_scheme = uri.is_empty()
            || uri == "about:blank"
            || uri.starts_with("http://")
            || uri.starts_with("https://");
        if !web_scheme {
            eprintln!(">>> QUARK_POPUP: blocked (non-web scheme): {}", uri);
            return None;
        }
        if REQUIRE_USER_GESTURE && !user_gesture {
            eprintln!(">>> QUARK_POPUP: blocked (no user gesture): {}", uri);
            return None;
        }

        // Decide: real tab, or login popup window?
        //  - <a target="_blank"> (LinkClicked) is always a tab, even if the
        //    link points at a login page - that's what the site asked for.
        //  - window.open() (Other) is a popup window only when the URL looks
        //    like an auth flow, or is empty/about:blank (the pre-open-then-
        //    navigate pattern OAuth libraries use, which we can't classify yet).
        let is_link_click = matches!(action.navigation_type(), NavigationType::LinkClicked);
        let is_blank = uri.is_empty() || uri == "about:blank";
        let open_as_tab = !is_blank && (is_link_click || !looks_like_auth_popup(&uri));
        eprintln!(
            ">>> QUARK_POPUP: link_click={} blank={} -> {}",
            is_link_click,
            is_blank,
            if open_as_tab { "TAB" } else { "POPUP" }
        );
        if open_as_tab {
            open_in_new_tab(&app_handle, uri);
            // Returning None cancels WebKit's own window creation.
            return None;
        }

        let content_manager = UserContentManager::new();

        let pending_candidate: Rc<RefCell<Option<BridgeMsg>>> = Rc::new(RefCell::new(None));

        let bridge_pending = pending_candidate.clone();
        content_manager.register_script_message_handler("qbPwBridge");
        content_manager.connect_script_message_received(Some("qbPwBridge"), move |_ucm, js_result| {
            let Some(payload) = js_result.js_value().map(|v| v.to_string()) else {
                eprintln!(">>> QUARK_POPUP_PW: could not read bridge payload");
                return;
            };
            let msg: BridgeMsg = match serde_json::from_str(&payload) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!(">>> QUARK_POPUP_PW: bad JSON payload ({}): {}", e, payload);
                    return;
                }
            };
            *bridge_pending.borrow_mut() = Some(msg);
        });

        let script = UserScript::new(
            PASSWORD_CAPTURE_JS,
            UserContentInjectedFrames::TopFrame,
            UserScriptInjectionTime::Start,
            &[],
            &[],
        );
        content_manager.add_script(&script);

        let popup = WebView::builder()
            .related_view(opener)
            .user_content_manager(&content_manager)
            .build();
        if let Some(settings) = WebViewExt::settings(opener) {
            popup.set_settings(&settings);
        }

        {
            let popup_for_request = popup.clone();
            let app_handle_for_request = app_handle.clone();
            content_manager.register_script_message_handler("qbPwRequest");
            content_manager.connect_script_message_received(Some("qbPwRequest"), move |_ucm, js_result| {
                eprintln!(">>> QUARK_POPUP_PW_DEBUG: qbPwRequest message received");
                let Some(origin) = js_result.js_value().map(|v| v.to_string()) else {
                    eprintln!(">>> QUARK_POPUP_PW: could not read qbPwRequest payload");
                    return;
                };
                eprintln!(">>> QUARK_POPUP_PW_DEBUG: qbPwRequest origin={}", origin);
                let creds = crate::get_passwords_for_origin_impl(&app_handle_for_request, &origin)
                    .unwrap_or_default();
                eprintln!(">>> QUARK_POPUP_PW_DEBUG: found {} saved credential(s) for origin", creds.len());
                let json = serde_json::to_string(&creds).unwrap_or_else(|_| "[]".to_string());
                let escaped = serde_json::to_string(&json).unwrap_or_else(|_| "\"[]\"".to_string());
                popup_for_request.evaluate_javascript(
                    &format!("if (window.__qbApplyCreds) window.__qbApplyCreds(JSON.parse({}));", escaped),
                    None,
                    None,
                    None::<&webkit2gtk::gio::Cancellable>,
                    |result| {
                        if let Err(e) = result {
                            eprintln!(">>> QUARK_POPUP_PW_DEBUG: evaluate_javascript callback failed: {}", e);
                        } else {
                            eprintln!(">>> QUARK_POPUP_PW_DEBUG: evaluate_javascript callback succeeded");
                        }
                    },
                );
            });
        }

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_default_size(POPUP_DEFAULT_W, POPUP_DEFAULT_H);
        if let Some(parent) = opener
            .toplevel()
            .and_then(|t| t.downcast::<gtk::Window>().ok())
        {
            window.set_transient_for(Some(&parent));
            window.set_destroy_with_parent(true);
        }

        let header = gtk::HeaderBar::new();
        header.set_show_close_button(true);
        header.set_title(Some(&origin_of(&uri)));
        window.set_titlebar(Some(&header));

        {
            let header = header.clone();
            popup.connect_uri_notify(move |view| {
                if let Some(u) = view.uri() {
                    header.set_title(Some(&origin_of(u.as_str())));
                }
            });
        }

        window.add(&popup);

        {
            let window = window.clone();
            popup.connect_ready_to_show(move |_| window.show_all());
        }
        {
            let window = window.clone();
            let pending = pending_candidate.clone();
            let app_handle = app_handle.clone();
            popup.connect_close(move |_| {
                flush_pending_candidate(&pending, &app_handle, "page window.close()");
                window.close();
            });
        }
        {
            let pending = pending_candidate.clone();
            let app_handle = app_handle.clone();
            window.connect_destroy(move |_| {
                flush_pending_candidate(&pending, &app_handle, "user closed window");
            });
        }

        install(&popup, app_handle.clone());

        Some(popup.upcast::<gtk::Widget>())
    });
}
