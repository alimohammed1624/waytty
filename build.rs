fn main() {
    // Route libxkbcommon's keymap compilation through src/xkb_fallback.rs,
    // which falls back to a built-in US keymap without the XKB data files.
    println!("cargo:rustc-link-arg=-Wl,--wrap=xkb_keymap_new_from_names");
    println!("cargo:rerun-if-changed=build.rs");
    // Release builds (.github/scripts/build-release.sh) set this to the
    // tarball's target; it enables updating on start (src/update.rs).
    println!("cargo:rerun-if-env-changed=WAYTTY_RELEASE_TARGET");
}
