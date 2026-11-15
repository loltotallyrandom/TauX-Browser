// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

#![allow(clippy::arc_with_non_send_sync)]
#![allow(clippy::too_many_arguments)]

mod cef_impl;
mod devtools;
mod dialog;
/// The `Last Version` breadcrumb in the root cache path, and what a rollback to an older CEF
/// does with the profile a newer one left there.
mod downgrade;
/// The diagnostic environment variables Chromium and CEF read, and the policy over them.
mod environment;
mod external_message_pump;
mod frame;
pub use dialog::{
  NativeDialogKind, NativeDialogObservation, NativeDialogSnapshot, NativeDialogToken,
};
pub use environment::DebugEnvironment;
mod frame_navigation;
/// The languages the user asked their operating system for.
mod key_hook;
pub use key_hook::{set_key_hook, KeyHook, KeyInfo, KeyPhase, MOD_ALT, MOD_CTRL, MOD_META, MOD_SHIFT};
mod locale;
mod macros;
mod offscreen;
pub use offscreen::{CursorHandler, Offscreen, OffscreenView};
mod platform;
mod popup;
mod runtime;
// `SandboxPolicy` itself is public API and lives in `runtime`; this module holds the
// decision behind it.
mod sandbox;
/// Helpers for the Chromium command line the runtime hands to CEF.
mod switches;
mod tauri_ext;
mod webview;
pub use devtools::{DevToolsMessageIdExhausted, allocate_devtools_message_id};
pub use frame::{FrameEvent, FrameEventHandler, FrameEventKind};
pub use frame_navigation::{FrameNavigationState, NativeDocumentToken};
mod window;
mod window_builder;
mod window_handle;

pub use cef::sys::CEF_API_VERSION_LAST;
#[cfg(target_os = "macos")]
pub use platform::macos::setup_application as prepare_macos_application;
pub use runtime::*;
pub use tauri_ext::*;
/// Marks the application entry point so non-browser CEF processes (renderer, GPU, ...) are handled.
pub use tauri_macros::cef_entry_point;
pub use webview::*;
pub use window::{CefWindowDispatcher, NativeWindowToken};
pub use window_builder::WindowBuilderWrapper;

// ---- Quark patch: network-level request filter -----------------------------------------------------
/// Decides whether to cancel a request. Arguments: `(url, source_url, request_type)`, where `request_type`
/// uses ad-blocker names (`script`, `image`, `stylesheet`, `subdocument`, `xhr`, `font`, `media`, `ping`,
/// `object`, `other`). Return `true` to cancel the request. It runs on CEF's network (IO) thread for every
/// request except main-frame navigations, so it has to be fast and must not block.
pub type RequestFilter = dyn Fn(&str, &str, &str) -> bool + Send + Sync + 'static;
static REQUEST_FILTER: std::sync::OnceLock<Box<RequestFilter>> = std::sync::OnceLock::new();

/// Installs the request filter (the first call wins).
pub fn set_request_filter(filter: impl Fn(&str, &str, &str) -> bool + Send + Sync + 'static) {
  let _ = REQUEST_FILTER.set(Box::new(filter));
}

pub(crate) fn request_filter() -> Option<&'static RequestFilter> {
  REQUEST_FILTER.get().map(|filter| &**filter)
}
