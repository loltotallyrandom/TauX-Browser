// Quark patch: app-level keyboard hook, called from CEF's OnPreKeyEvent
// before the page (and before Chromium's reserved shortcuts) see the key.
use std::sync::OnceLock;

/// Phase of the CEF key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPhase { RawKeyDown, KeyDown, KeyUp, Char }

#[derive(Clone, Copy, Debug)]
pub struct KeyInfo {
  pub phase: KeyPhase,
  /// Windows virtual-key code (CEF normalizes to this on every platform).
  pub vk: i32,
  /// Bits: shift=1, ctrl=2, alt=4, meta=8.
  pub mods: u32,
  pub is_repeat: bool,
}

pub const MOD_SHIFT: u32 = 1;
pub const MOD_CTRL: u32 = 2;
pub const MOD_ALT: u32 = 4;
pub const MOD_META: u32 = 8;

/// Return true to swallow the key (page never sees it). `label` is the label
/// of the webview that has keyboard focus. Called on the CEF UI thread: do not block.
pub type KeyHook = Box<dyn Fn(&str, KeyInfo) -> bool + Send + Sync>;

static HOOK: OnceLock<KeyHook> = OnceLock::new();

pub fn set_key_hook(hook: KeyHook) -> bool { HOOK.set(hook).is_ok() }

pub(crate) fn run(label: &str, info: KeyInfo) -> bool {
  HOOK.get().map(|h| h(label, info)).unwrap_or(false)
}
