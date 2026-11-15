fn main() {
    println!("cargo:rustc-check-cfg=cfg(webkit)");
    tauri_build::build()
}
