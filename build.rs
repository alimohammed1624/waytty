fn main() {
    // Route libxkbcommon's keymap compilation through src/xkb_fallback.rs,
    // which falls back to a built-in US keymap without the XKB data files.
    println!("cargo:rustc-link-arg=-Wl,--wrap=xkb_keymap_new_from_names");
    println!("cargo:rerun-if-changed=build.rs");
}
