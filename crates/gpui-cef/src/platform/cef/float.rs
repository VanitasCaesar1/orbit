//! Picture in Picture that the browser starts, from the functions
//! `patches/cef/cef-media-float.patch` adds to the framework. A page's video
//! floats as it does from Chrome's own media controls: nothing is done in
//! the page's name, so the page gets no click to use for anything else. A
//! CEF without the patch has none of them, and nothing floats this way.

use std::{ffi::c_int, path::Path, sync::OnceLock};

/// `orbit_media_*(browser_id) -> 0 or 1`, as embedder_media.h has them.
type Call = unsafe extern "C" fn(c_int) -> c_int;

struct Calls {
    can_float: Call,
    float: Call,
    unfloat: Call,
}

static CALLS: OnceLock<Calls> = OnceLock::new();

/// Finds the functions in the CEF in `framework`. Call on the main thread,
/// once CEF is initialized.
pub(crate) fn connect(framework: &Path) {
    let find = |name| super::passwords::symbol(framework, name);
    let (Some(can_float), Some(float), Some(unfloat)) = (
        find(c"orbit_media_can_float"),
        find(c"orbit_media_float"),
        find(c"orbit_media_unfloat"),
    ) else {
        log::info!("this CEF cannot float videos by itself");
        return;
    };
    // SAFETY: these are the functions of those names, declared as the
    // patch's header has them.
    let calls = unsafe {
        Calls {
            can_float: std::mem::transmute::<*mut std::ffi::c_void, Call>(can_float),
            float: std::mem::transmute::<*mut std::ffi::c_void, Call>(float),
            unfloat: std::mem::transmute::<*mut std::ffi::c_void, Call>(unfloat),
        }
    };
    let _ = CALLS.set(calls);
}

/// Whether the CEF in use floats videos by itself.
pub(crate) fn connected() -> bool {
    CALLS.get().is_some()
}

fn call(browser: i32, pick: impl Fn(&Calls) -> Call) -> bool {
    match CALLS.get() {
        // SAFETY: on the main thread, which is CEF's UI thread here, with a
        // browser id the function looks up and may not find.
        Some(calls) if browser != 0 => (unsafe { pick(calls)(browser) }) == 1,
        _ => false,
    }
}

pub(crate) fn can_float(browser: i32) -> bool {
    call(browser, |calls| calls.can_float)
}

pub(crate) fn float(browser: i32) -> bool {
    call(browser, |calls| calls.float)
}

pub(crate) fn unfloat(browser: i32) -> bool {
    call(browser, |calls| calls.unfloat)
}
