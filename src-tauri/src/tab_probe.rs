use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use tauri::{AppHandle, Emitter, Runtime, Webview};
use tauri_runtime_cef::{
    allocate_devtools_message_id, AsCefWebviewDispatcher, DevToolsProtocol, WebviewCefExt,
};

const PROBE_EVERY: Duration = Duration::from_secs(1);
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(8);
const CHROME_LABEL: &str = "chrome"; // label of your chrome webview

struct State {
    /// (devtools message id, when it was sent) for the probe still waiting on a reply
    pending: Mutex<Option<(i32, Instant)>>,
    alerted: AtomicBool,
    stop: AtomicBool,
}

pub struct TabProbe {
    state: Arc<State>,
}

impl TabProbe {
    /// Call when the tab is closed.
    pub fn stop(&self) {
        self.state.stop.store(true, Ordering::Relaxed);
    }
}

/// Start probing one tab. `should_probe` is asked once per tick; return true only when
/// the tab is the active one, not suspended, not minimized, and has no native dialog open.
pub fn start<R>(
    app: AppHandle<R>,
    tab_id: u64,
    webview: Webview<R>,
    should_probe: impl Fn() -> bool + Send + 'static,
) -> Option<TabProbe>
where
    R: Runtime,
    R::WebviewDispatcher: AsCefWebviewDispatcher,
{
    let state = Arc::new(State {
        pending: Mutex::new(None),
        alerted: AtomicBool::new(false),
        stop: AtomicBool::new(false),
    });

    // Reply side: any result with our id means the renderer is alive (success or error).
    {
        let st = state.clone();
        let app = app.clone();
        webview
            .on_dev_tools_protocol(move |p| {
                if let DevToolsProtocol::MethodResult { message_id, .. } = p {
                    let mut pending = st.pending.lock().unwrap();
                    if matches!(*pending, Some((id, _)) if id == message_id) {
                        *pending = None;
                        drop(pending);
                        if st.alerted.swap(false, Ordering::Relaxed) {
                            let _ = app.emit_to(CHROME_LABEL, "qb-tab-responsive", tab_id);
                        }
                    }
                }
            })
            .ok()?;
    }

    // Send side.
    {
        let st = state.clone();
        std::thread::spawn(move || {
            while !st.stop.load(Ordering::Relaxed) {
                std::thread::sleep(PROBE_EVERY);

                if !should_probe() {
                    *st.pending.lock().unwrap() = None;
                    if st.alerted.swap(false, Ordering::Relaxed) {
                        let _ = app.emit_to(CHROME_LABEL, "qb-tab-responsive", tab_id);
                    }
                    continue;
                }

                let mut pending = st.pending.lock().unwrap();
                match *pending {
                    // A probe is in flight: don't queue more behind a stuck renderer.
                    Some((_, sent)) => {
                        let overdue = sent.elapsed() > UNRESPONSIVE_AFTER;
                        drop(pending);
                        if overdue && !st.alerted.swap(true, Ordering::Relaxed) {
                            let _ = app.emit_to(CHROME_LABEL, "qb-tab-unresponsive", tab_id);
                        }
                    }
                    None => {
                        if let Ok(id) = allocate_devtools_message_id() {
                            let msg = format!(
                                r#"{{"id":{id},"method":"Runtime.evaluate","params":{{"expression":"1","silent":true,"returnByValue":true}}}}"#
                            );
                            if webview.send_dev_tools_message(msg.as_bytes()).is_ok() {
                                *pending = Some((id, Instant::now()));
                            }
                        }
                    }
                }
            }
        });
    }

    Some(TabProbe { state })
}
