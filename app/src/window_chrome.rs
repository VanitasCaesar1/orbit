//! The window's own macOS controls, beyond what gpui exposes.

use gpui::Window;
#[cfg(target_os = "macos")]
use objc2::{msg_send, runtime::AnyObject, runtime::Bool};
#[cfg(target_os = "macos")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Shows or hides the traffic lights. They live in the sidebar's top strip,
/// so with the sidebar hidden they go too, as in Arc, instead of pushing the
/// page down to make room for them.
#[cfg(target_os = "macos")]
pub fn set_traffic_lights_hidden(window: &Window, hidden: bool) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // NSWindowCloseButton, NSWindowMiniaturizeButton, NSWindowZoomButton.
    const BUTTONS: [u64; 3] = [0, 1, 2];
    // SAFETY: AppKit messages to gpui's own view and window, on the main
    // thread; nothing here calls back into gpui.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        for kind in BUTTONS {
            let button: *mut AnyObject = msg_send![ns_window, standardWindowButton: kind];
            if let Some(button) = button.as_ref() {
                let _: () = msg_send![button, setHidden: Bool::new(hidden)];
            }
        }
    }
}

/// Core Graphics' affine transform, for sliding the traffic lights.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct CGAffineTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

// SAFETY: six doubles, as Core Graphics declares it.
#[cfg(target_os = "macos")]
unsafe impl objc2::Encode for CGAffineTransform {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
        "CGAffineTransform",
        &[
            objc2::Encoding::Double,
            objc2::Encoding::Double,
            objc2::Encoding::Double,
            objc2::Encoding::Double,
            objc2::Encoding::Double,
            objc2::Encoding::Double,
        ],
    );
}

/// Draws the traffic lights `offset` points to the right of their place
/// (left, if negative) and `alpha` solid, from 0 to 1: they ride and fade
/// with the sidebar they sit in. Only how their layers are drawn changes:
/// AppKit puts the buttons themselves straight back when they are moved.
#[cfg(target_os = "macos")]
pub fn place_traffic_lights(window: &Window, offset: f32, alpha: f32) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let transaction = objc2::runtime::AnyClass::get(c"CATransaction");
        // Layer changes animate by default; these have to follow the sidebar
        // frame by frame.
        if let Some(transaction) = transaction {
            let _: () = msg_send![transaction, begin];
            let _: () = msg_send![transaction, setDisableActions: Bool::YES];
        }
        for kind in [0u64, 1, 2] {
            let button: *mut AnyObject = msg_send![ns_window, standardWindowButton: kind];
            let Some(button) = button.as_ref() else {
                continue;
            };
            let layer: *mut AnyObject = msg_send![button, layer];
            if let Some(layer) = layer.as_ref() {
                // On the layer too: a new alpha for the button itself has
                // AppKit lay the titlebar out again, back at its defaults.
                let _: () = msg_send![layer, setOpacity: alpha];
                // Only sideways: AppKit keeps a shift of its own in there.
                let mut slide: CGAffineTransform = msg_send![layer, affineTransform];
                slide.tx = offset as f64;
                let _: () = msg_send![layer, setAffineTransform: slide];
            }
        }
        if let Some(transaction) = transaction {
            let _: () = msg_send![transaction, commit];
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn place_traffic_lights(_window: &Window, _offset: f32, _alpha: f32) {}

/// Lets the user resize a window opened without a titlebar, which gpui
/// leaves at a fixed size whatever `is_resizable` says.
#[cfg(target_os = "macos")]
pub fn make_resizable(window: &Window) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    const NS_WINDOW_STYLE_MASK_RESIZABLE: u64 = 1 << 3;
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let mask: u64 = msg_send![ns_window, styleMask];
        let _: () = msg_send![ns_window, setStyleMask: mask | NS_WINDOW_STYLE_MASK_RESIZABLE];
    }
}

/// Holds a window at one size, so its edges cannot be dragged, or with `None`
/// lets it go again, down to the smallest a browser window gets. The window
/// stays a resizable one as far as AppKit is concerned: only its limits move.
#[cfg(target_os = "macos")]
pub fn hold_size(window: &Window, size: Option<(f64, f64)>) {
    use objc2_foundation::NSSize;
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // The smallest a browser window gets (`window_min_size` in main.rs), and
    // no largest to speak of.
    let (least, most) = match size {
        Some((width, height)) => (NSSize::new(width, height), NSSize::new(width, height)),
        None => (NSSize::new(720., 480.), NSSize::new(100_000., 100_000.)),
    };
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let _: () = msg_send![ns_window, setContentMinSize: least];
        let _: () = msg_send![ns_window, setContentMaxSize: most];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn hold_size(_window: &Window, _size: Option<(f64, f64)>) {}

/// Grows or shrinks a window to `width` by `height` about its middle, kept on
/// its screen, with AppKit's own animation. It only starts it: the frames
/// come from the run loop afterwards, so nothing here calls back into gpui.
#[cfg(target_os = "macos")]
pub fn grow_to(window: &Window, width: f64, height: f64) {
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: as in `set_traffic_lights_hidden`. The animator proxy only
    // changes the window's frame over time.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let frame: NSRect = msg_send![ns_window, frame];
        let screen: *mut AnyObject = msg_send![ns_window, screen];
        let room: NSRect = match screen.as_ref() {
            Some(screen) => msg_send![screen, visibleFrame],
            None => return,
        };
        let (width, height) = (width.min(room.size.width), height.min(room.size.height));
        let within = |middle: f64, size: f64, from: f64, span: f64| {
            (middle - size / 2.).clamp(from, (from + span - size).max(from))
        };
        let x = within(
            frame.origin.x + frame.size.width / 2.,
            width,
            room.origin.x,
            room.size.width,
        );
        let y = within(
            frame.origin.y + frame.size.height / 2.,
            height,
            room.origin.y,
            room.size.height,
        );
        let grown = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        let animator: *mut AnyObject = msg_send![ns_window, animator];
        if let Some(animator) = animator.as_ref() {
            let _: () = msg_send![animator, setFrame: grown, display: Bool::YES];
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn grow_to(_window: &Window, _width: f64, _height: f64) {}

/// Hides a window without taking it off screen, or shows it again with a
/// short fade, as macOS's own popovers come in. With a shadow either way:
/// a transparent window has none of its own.
#[cfg(target_os = "macos")]
pub fn set_shown(window: &Window, shown: bool) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: as in `set_traffic_lights_hidden`. The animator proxy only
    // changes the window's alpha over time.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let _: () = msg_send![ns_window, setHasShadow: Bool::new(true)];
        let alpha = if shown { 1.0f64 } else { 0.0f64 };
        let animator: *mut AnyObject = match shown {
            true => msg_send![ns_window, animator],
            false => std::ptr::null_mut(),
        };
        match animator.as_ref() {
            Some(animator) => {
                let _: () = msg_send![animator, setAlphaValue: alpha];
            }
            None => {
                let _: () = msg_send![ns_window, setAlphaValue: alpha];
            }
        }
        let _: () = msg_send![ns_window, invalidateShadow];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_shown(_window: &Window, _shown: bool) {}

#[cfg(not(target_os = "macos"))]
pub fn set_traffic_lights_hidden(_window: &Window, _hidden: bool) {}

#[cfg(not(target_os = "macos"))]
pub fn make_resizable(_window: &Window) {}

/// Where a window is on the screen, as AppKit has it.
#[derive(Clone, Copy)]
pub struct ScreenFrame(#[cfg(target_os = "macos")] objc2_foundation::NSRect);

/// Where `window` is now, for [`lay_over`].
#[cfg(target_os = "macos")]
pub fn screen_frame(window: &Window) -> Option<ScreenFrame> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let ns_window = ns_window.as_ref()?;
        Some(ScreenFrame(msg_send![ns_window, frame]))
    }
}

#[cfg(not(target_os = "macos"))]
pub fn screen_frame(_window: &Window) -> Option<ScreenFrame> {
    None
}

/// Puts a see-through panel exactly over the browser window it was opened
/// for, whose frame is `over`, whatever macOS made of the bounds it was
/// opened with: a fullscreen window's are not where a new window is
/// ordinarily let be.
///
/// It happens a turn of the run loop later, with the panel unseen until
/// then: AppKit tells gpui of the move there and then, and gpui cannot hear
/// it while it is still opening the window.
#[cfg(target_os = "macos")]
pub fn lay_over(panel: &Window, over: Option<ScreenFrame>, cx: &gpui::App) {
    use objc2::rc::Retained;

    let Some(ScreenFrame(frame)) = over else {
        return;
    };
    let Ok(handle) = HasWindowHandle::window_handle(panel) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: as in `set_traffic_lights_hidden`. The window is held until
    // the task has run, on this thread, and gpui does not free a window when
    // it closes one, so one closed in between only ignores what it is told.
    let ns_window = unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = Retained::retain(ns_window) else {
            return;
        };
        let _: () = msg_send![&*ns_window, setAlphaValue: 0.0f64];
        // macOS gives a window a shadow in the shape of what is drawn in it,
        // with a hairline around it. Around a bar that draws a soft shadow
        // of its own, that is a line some way out from the bar.
        let _: () = msg_send![&*ns_window, setHasShadow: Bool::new(false)];
        ns_window
    };
    cx.foreground_executor()
        .spawn(async move {
            // SAFETY: as above.
            unsafe {
                let _: () = msg_send![&*ns_window, setFrame: frame, display: Bool::new(true)];
                let _: () = msg_send![&*ns_window, setAlphaValue: 1.0f64];
            }
        })
        .detach();
}

#[cfg(not(target_os = "macos"))]
pub fn lay_over(_panel: &Window, _over: Option<ScreenFrame>, _cx: &gpui::App) {}

/// The number macOS knows a window by, for [`show_behind`].
#[cfg(target_os = "macos")]
pub fn window_number(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let ns_window = ns_window.as_ref()?;
        Some(msg_send![ns_window, windowNumber])
    }
}

#[cfg(not(target_os = "macos"))]
pub fn window_number(_window: &Window) -> Option<isize> {
    None
}

/// Puts a window that was opened unshown on the screen just behind the
/// window numbered `front`, or behind every window if there is none. It does
/// not become the one the keyboard goes to, and the app does not come
/// forward: for a window that something other than the user opened.
///
/// A turn of the run loop later, as in [`lay_over`]: AppKit tells gpui that
/// the window is showing there and then, and gpui cannot hear it while it is
/// in the middle of something.
#[cfg(target_os = "macos")]
pub fn show_behind(window: &Window, front: Option<isize>, cx: &gpui::App) {
    use objc2::rc::Retained;

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    /// `NSWindowBelow`.
    const BELOW: isize = -1;
    // SAFETY: as in `lay_over`.
    let ns_window = unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = Retained::retain(ns_window) else {
            return;
        };
        ns_window
    };
    cx.foreground_executor()
        .spawn(async move {
            // SAFETY: as above.
            unsafe {
                let was_showing: Bool = msg_send![&*ns_window, isVisible];
                let _: () = msg_send![
                    &*ns_window,
                    orderWindow: BELOW,
                    relativeTo: front.unwrap_or(0)
                ];
                let number: isize = msg_send![&*ns_window, windowNumber];
                log::debug!(
                    target: "input",
                    "window {number} shown behind {front:?}; it was showing already: {}",
                    was_showing.as_bool()
                );
            }
        })
        .detach();
}

#[cfg(not(target_os = "macos"))]
pub fn show_behind(_window: &Window, _front: Option<isize>, _cx: &gpui::App) {}

/// Brings a window in front of the others without it taking the keyboard
/// and without bringing the app forward: for a question in a window that
/// something other than the person opened, which a stray key press should
/// not answer. A turn of the run loop later, as [`show_behind`] is.
#[cfg(target_os = "macos")]
pub fn show_in_front_quietly(window: &Window, cx: &gpui::App) {
    use objc2::rc::Retained;

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    /// `NSWindowAbove`.
    const ABOVE: isize = 1;
    // SAFETY: as in `lay_over`.
    let ns_window = unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = Retained::retain(ns_window) else {
            return;
        };
        ns_window
    };
    cx.foreground_executor()
        .spawn(async move {
            // SAFETY: as above. Ordering a window changes neither the key
            // window nor the active app.
            unsafe {
                let _: () = msg_send![&*ns_window, orderWindow: ABOVE, relativeTo: 0isize];
            }
        })
        .detach();
}

#[cfg(not(target_os = "macos"))]
pub fn show_in_front_quietly(_window: &Window, _cx: &gpui::App) {}

/// Puts a panel window above everything, where a pop-up starts out, or
/// brings it down among ordinary windows. A file picker opens among those:
/// a panel left above them covers it.
#[cfg(target_os = "macos")]
pub fn float_over_everything(window: &Window, over: bool) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    /// `NSNormalWindowLevel` and `NSPopUpMenuWindowLevel`.
    const LEVELS: (isize, isize) = (0, 101);
    // SAFETY: as in `set_traffic_lights_hidden`.
    unsafe {
        let view = handle.ns_view.as_ptr() as *const AnyObject;
        let ns_window: *mut AnyObject = msg_send![&*view, window];
        let Some(ns_window) = ns_window.as_ref() else {
            return;
        };
        let level = if over { LEVELS.1 } else { LEVELS.0 };
        let _: () = msg_send![ns_window, setLevel: level];
        if over {
            let _: () =
                msg_send![ns_window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn float_over_everything(_window: &Window, _over: bool) {}

/// Sends macOS what has been done to windows so far, now, where it would
/// otherwise go at the end of the run loop's turn. A window just opened is
/// not on its way to the screen until this has gone, and a start has work to
/// do on this thread before the turn ends.
#[cfg(target_os = "macos")]
pub fn tell_the_screen_now() {
    // SAFETY: a class method with no arguments, called on the main thread,
    // where AppKit's own commit would run.
    unsafe {
        let _: () = msg_send![objc2::class!(CATransaction), flush];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn tell_the_screen_now() {}

/// Covers a window with a plain color, or takes the cover away again.
///
/// A window is on the screen before anything has been drawn in it, and bare,
/// a blurred one is light glass. The cover is a view of its own on top of
/// everything else in the window, which shows without a frame having been
/// drawn. `color` is 0xRRGGBB.
#[cfg(target_os = "macos")]
pub fn set_ground(window: &Window, color: Option<u32>) {
    use std::{cell::RefCell, collections::HashMap};

    use objc2_foundation::NSRect;

    thread_local! {
        /// The cover each window has, by the window's own view.
        static COVERS: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());
    }
    /// `NSViewWidthSizable | NSViewHeightSizable`.
    const FILLS_ITS_PARENT: usize = 2 | 16;

    /// Core Graphics' color type, as the layer's background takes it.
    #[repr(C)]
    struct CGColor {
        _private: [u8; 0],
    }
    // SAFETY: matches how Objective-C encodes a `CGColorRef`.
    unsafe impl objc2::RefEncode for CGColor {
        const ENCODING_REF: objc2::Encoding =
            objc2::Encoding::Pointer(&objc2::Encoding::Struct("CGColor", &[]));
    }

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let view = handle.ns_view.as_ptr() as *mut AnyObject;
    let before = COVERS.with(|covers| covers.borrow_mut().remove(&(view as usize)));
    // SAFETY: as in `set_traffic_lights_hidden`. A cover is kept alive by the
    // view it is in, and is only ever taken out of it here, on this thread.
    unsafe {
        if let Some(before) = before {
            let _: () = msg_send![before as *mut AnyObject, removeFromSuperview];
        }
        let Some(color) = color else {
            return;
        };
        let part = |shift: u32| f64::from((color >> shift) & 0xff) / 255.;
        let ns_color: *mut AnyObject = msg_send![
            objc2::class!(NSColor),
            colorWithSRGBRed: part(16),
            green: part(8),
            blue: part(0),
            alpha: 1.0f64
        ];
        // Typed, not `c_void`: debug builds check a message's types against
        // the method's, and a `^v` for a `CGColorRef` panics there.
        let cg_color: *mut CGColor = msg_send![ns_color, CGColor];
        let bounds: NSRect = msg_send![view, bounds];
        let cover: *mut AnyObject = msg_send![objc2::class!(NSView), alloc];
        let cover: *mut AnyObject = msg_send![cover, initWithFrame: bounds];
        if cover.is_null() {
            return;
        }
        let _: () = msg_send![cover, setWantsLayer: Bool::new(true)];
        let layer: *mut AnyObject = msg_send![cover, layer];
        let _: () = msg_send![layer, setBackgroundColor: cg_color];
        let _: () = msg_send![cover, setAutoresizingMask: FILLS_ITS_PARENT];
        let _: () = msg_send![view, addSubview: cover];
        // The view it is in holds it now.
        let _: () = msg_send![cover, release];
        COVERS.with(|covers| covers.borrow_mut().insert(view as usize, cover as usize));
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_ground(_window: &Window, _color: Option<u32>) {}
