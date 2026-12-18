pub fn debug_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| cfg!(debug_assertions) || std::env::var_os("TAUX_DEBUG").is_some())
}

macro_rules! dlog {
    ($($t:tt)*) => {{
        if $crate::macros::debug_on() {
            eprintln!($($t)*);
        }
    }};
}
