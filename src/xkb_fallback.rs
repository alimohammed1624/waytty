//! A built-in US keymap for machines without the XKB data files
//! (xkeyboard-config / xkb-data), so the release binary runs without them.
//!
//! Smithay compiles the seat's keymap from RMLVO names, which needs those
//! files. The build links with `--wrap=xkb_keymap_new_from_names` (see
//! build.rs), which routes every call through the wrapper below: when the
//! normal compile fails and the request is the default US keymap, it loads
//! the embedded compiled keymap with `xkb_keymap_new_from_string` instead.
//! Other layouts still fail, so `--xkb-layout de` without the data files is
//! a clear error rather than a silent US keymap.

use std::ffi::{CStr, c_char, c_int, c_void};

/// `xkb_keymap_new_from_names(context, rules=evdev, model=pc105, layout=us)`
/// as text, from `xkbcli compile-keymap --rules evdev --model pc105 --layout us`.
const FALLBACK_KEYMAP: &str = concat!(include_str!("fallback.xkb"), "\0");

const XKB_KEYMAP_FORMAT_TEXT_V1: c_int = 1;

/// `struct xkb_rule_names`.
#[repr(C)]
pub struct RuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

unsafe extern "C" {
    fn __real_xkb_keymap_new_from_names(ctx: *mut c_void, names: *const RuleNames, flags: c_int) -> *mut c_void;
    fn xkb_keymap_new_from_string(ctx: *mut c_void, string: *const c_char, format: c_int, flags: c_int) -> *mut c_void;
}

/// Whether `names` asks for the keymap the fallback provides. Empty and NULL
/// fields mean the library defaults (evdev, pc105, us).
fn is_default_us(names: *const RuleNames) -> bool {
    if names.is_null() {
        return true;
    }
    let n = unsafe { &*names };
    let ok = |p: *const c_char, allowed: &[u8]| {
        p.is_null() || {
            let v = unsafe { CStr::from_ptr(p) }.to_bytes();
            v.is_empty() || v == allowed
        }
    };
    ok(n.rules, b"evdev")
        && ok(n.model, b"pc105")
        && ok(n.layout, b"us")
        && ok(n.variant, b"")
        && ok(n.options, b"")
}

/// Linker-wrapped `xkb_keymap_new_from_names`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_xkb_keymap_new_from_names(
    ctx: *mut c_void,
    names: *const RuleNames,
    flags: c_int,
) -> *mut c_void {
    let keymap = unsafe { __real_xkb_keymap_new_from_names(ctx, names, flags) };
    if !keymap.is_null() || ctx.is_null() || !is_default_us(names) {
        return keymap;
    }
    tracing::warn!("could not compile the US keymap (XKB data files missing?); using the built-in one");
    unsafe { xkb_keymap_new_from_string(ctx, FALLBACK_KEYMAP.as_ptr().cast(), XKB_KEYMAP_FORMAT_TEXT_V1, 0) }
}

#[cfg(test)]
mod tests {
    use smithay::input::keyboard::xkb;

    /// A context that sees no XKB data files at all.
    fn empty_context() -> xkb::Context {
        xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES | xkb::CONTEXT_NO_ENVIRONMENT_NAMES)
    }

    #[test]
    fn falls_back_to_builtin_us_keymap() {
        let ctx = empty_context();
        let km = xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
            .expect("fallback keymap");
        assert_eq!(km.layouts().next(), Some("English (US)"));
        // KEY_A (evdev 30) is xkb keycode 38 and types 'a'.
        let state = xkb::State::new(&km);
        assert_eq!(state.key_get_utf8(xkb::Keycode::new(38)), "a");
    }

    #[test]
    fn other_layouts_still_fail_without_data() {
        let ctx = empty_context();
        let km = xkb::Keymap::new_from_names(&ctx, "", "", "de", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS);
        assert!(km.is_none());
        let km = xkb::Keymap::new_from_names(&ctx, "", "", "us", "", Some("caps:escape".into()), 0);
        assert!(km.is_none());
    }
}
