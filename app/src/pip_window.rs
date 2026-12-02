//! The Picture in Picture window, as Arc has it: rounded, and kept a little
//! way in from the edges of the screen, in whichever corner it was left in.
//!
//! The window is Chromium's own (`VideoOverlayWindowViews`), made in this
//! process. Orbit does not make it, so it is found as it comes: AppKit tells
//! the whole app when any window moves, changes size or comes on screen, and
//! the one that is Chromium's frameless window floating above others is the
//! video. Its picture is clipped to rounded corners, and once the mouse is up
//! after a drag or a resize it slides into the nearest corner, the margin in
//! from the screen's edges, below the menu bar and above the Dock.

/// How far in from the edges of the screen the window stays, in points.
const MARGIN: f64 = 16.;
/// The corners' radius, in points.
const RADIUS: f64 = 12.;

/// Where the window goes in `room` (the screen without menu bar and Dock):
/// the corner nearest to it, `MARGIN` in, no larger than fits there with its
/// shape kept. As AppKit has rectangles: origin bottom left.
fn settled(frame: [f64; 4], room: [f64; 4]) -> [f64; 4] {
    let [x, y, width, height] = frame;
    let [room_x, room_y, room_width, room_height] = room;
    let fits_width = (room_width - 2. * MARGIN).max(1.);
    let fits_height = (room_height - 2. * MARGIN).max(1.);
    let shrink = (fits_width / width).min(fits_height / height).min(1.);
    let (width, height) = (width * shrink, height * shrink);
    let left = x + frame[2] / 2. < room_x + room_width / 2.;
    let bottom = y + frame[3] / 2. < room_y + room_height / 2.;
    let x = if left {
        room_x + MARGIN
    } else {
        room_x + room_width - MARGIN - width
    };
    let y = if bottom {
        room_y + MARGIN
    } else {
        room_y + room_height - MARGIN - height
    };
    [x, y, width, height]
}

#[cfg(target_os = "macos")]
mod native {
    use std::{
        cell::{Cell, RefCell},
        ptr::NonNull,
        time::{Duration, Instant},
    };

    use block2::RcBlock;
    use objc2::{
        msg_send,
        rc::{Retained, Weak},
        runtime::{AnyClass, AnyObject, Bool},
        sel,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    use super::{settled, RADIUS};

    /// `NSFloatingWindowLevel`, where Chromium's `kFloatingWindow` puts it.
    const FLOATING_LEVEL: isize = 3;
    /// The class of Chromium's frameless windows. The video's is one, made
    /// by `VideoOverlayWindowNativeWidgetMac`; so is Document Picture in
    /// Picture's (a Meet pop-out), and an app window's.
    const FRAMELESS_WINDOW: &str = "NativeWidgetMacFramelessNSWindow";
    /// `NSWindowStyleMaskTitled`. The video's window is made without it (only
    /// `NSWindowStyleMaskFullSizeContentView`), and gains only
    /// `NSWindowStyleMaskResizable` once it may be resized
    /// (`gfx::ApplyNSWindowSizeConstraints`); Document Picture in Picture's
    /// has it, for its own title bar.
    const TITLED: usize = 1;
    /// How long after placing a window its shadow is drawn again: macOS draws
    /// the first from the window before its picture is in.
    const SHADOW_AGAIN: f64 = 0.5;
    /// How often a drag is looked at to see whether it ended.
    const DRAG_CHECK: f64 = 0.1;
    /// How long a slide into the corner may take: moves meanwhile are the
    /// slide's own, not someone dragging.
    const SLIDING: Duration = Duration::from_millis(400);

    thread_local! {
        /// Video windows that moved or changed size, to settle once the mouse
        /// is up.
        static MOVED: RefCell<Vec<Weak<AnyObject>>> = const { RefCell::new(Vec::new()) };
        /// Video windows rounded already. Weak: a window closes without a
        /// word, and a new one may come at the same address.
        static ROUNDED: RefCell<Vec<Weak<AnyObject>>> = const { RefCell::new(Vec::new()) };
        /// Whether a timer is waiting for the mouse.
        static WAITING: Cell<bool> = const { Cell::new(false) };
        /// The last slide asked for: which window, where to, when.
        static SLIDE: RefCell<Option<(usize, [f64; 4], Instant)>> = const { RefCell::new(None) };
    }

    /// Starts following the app's windows. On the main thread, once.
    pub fn watch() {
        let names = [
            "NSWindowDidMoveNotification",
            "NSWindowDidResizeNotification",
            "NSWindowDidChangeOcclusionStateNotification",
            "NSWindowDidChangeScreenNotification",
        ];
        // SAFETY: AppKit messages on the main thread. The blocks run on the
        // main queue, which is the main thread.
        unsafe {
            let (Some(center_class), Some(queue_class)) = (
                AnyClass::get(c"NSNotificationCenter"),
                AnyClass::get(c"NSOperationQueue"),
            ) else {
                return;
            };
            let center: *mut AnyObject = msg_send![center_class, defaultCenter];
            let queue: *mut AnyObject = msg_send![queue_class, mainQueue];
            let Some(center) = center.as_ref() else {
                return;
            };
            for name in names {
                let block = RcBlock::new(|note: NonNull<AnyObject>| {
                    let window: *mut AnyObject = msg_send![note.as_ref(), object];
                    if let Some(window) = window.as_ref() {
                        window_changed(window);
                    }
                });
                let name = NSString::from_str(name);
                // The center keeps the observer for as long as the app runs.
                let _: *mut AnyObject = msg_send![
                    center,
                    addObserverForName: &*name,
                    object: std::ptr::null_mut::<AnyObject>(),
                    queue: queue,
                    usingBlock: &*block
                ];
            }
        }
    }

    /// Whether `window` is Chromium's floating video: frameless, above other
    /// windows, with no title bar and no edges to resize by. That leaves out
    /// Document Picture in Picture (titled and resizable) and the bar a
    /// screen share shows (another class, higher up).
    unsafe fn is_video_window(window: &AnyObject) -> bool {
        let level: isize = msg_send![window, level];
        if level != FLOATING_LEVEL {
            return false;
        }
        let style: usize = msg_send![window, styleMask];
        if style & TITLED != 0 {
            return false;
        }
        let name: Retained<NSString> = msg_send![window, className];
        name.to_string() == FRAMELESS_WINDOW
    }

    /// Whether `list` holds `window`. Forgets the windows gone meanwhile.
    fn holds(list: &mut Vec<Weak<AnyObject>>, window: &AnyObject) -> bool {
        list.retain(|weak| weak.load().is_some());
        list.iter().any(|weak| {
            weak.load()
                .is_some_and(|held| std::ptr::eq(Retained::as_ptr(&held), window))
        })
    }

    fn window_changed(window: &AnyObject) {
        // SAFETY: messages to a live window, on the main thread.
        unsafe {
            if !is_video_window(window) {
                return;
            }
            let visible: Bool = msg_send![window, isVisible];
            if !visible.as_bool() {
                return;
            }
            let first = !ROUNDED.with_borrow_mut(|rounded| holds(rounded, window));
            if first {
                if !round(window) {
                    return;
                }
                ROUNDED.with_borrow_mut(|rounded| rounded.push(Weak::new(window)));
                // Straight into place the first time, before it is seen.
                settle(window, false);
                shadow_again(window);
                return;
            }
            MOVED.with_borrow_mut(|moved| {
                if !holds(moved, window) {
                    moved.push(Weak::new(window));
                }
            });
            wait_for_mouse();
        }
    }

    /// Draws the window's shadow again in a moment, from its picture as it
    /// is then: the one drawn as it came was from a window with nothing in it.
    unsafe fn shadow_again(window: &AnyObject) {
        let _: () = msg_send![
            window,
            performSelector: sel!(invalidateShadow),
            withObject: std::ptr::null_mut::<AnyObject>(),
            afterDelay: SHADOW_AGAIN
        ];
    }

    /// Clips the window's picture to rounded corners and gives it a shadow
    /// to match. Says whether it could.
    unsafe fn round(window: &AnyObject) -> bool {
        let view: *mut AnyObject = msg_send![window, contentView];
        let Some(view) = view.as_ref() else {
            return false;
        };
        let _: () = msg_send![view, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![view, layer];
        let Some(layer) = layer.as_ref() else {
            return false;
        };
        let _: () = msg_send![layer, setCornerRadius: RADIUS];
        let _: () = msg_send![layer, setMasksToBounds: true];
        let continuous = NSString::from_str("continuous");
        let _: () = msg_send![layer, setCornerCurve: &*continuous];
        if let Some(color) = AnyClass::get(c"NSColor") {
            let clear: *mut AnyObject = msg_send![color, clearColor];
            let _: () = msg_send![window, setBackgroundColor: clear];
        }
        let _: () = msg_send![window, setOpaque: false];
        let _: () = msg_send![window, setHasShadow: true];
        let _: () = msg_send![window, invalidateShadow];
        log::info!("rounded the Picture in Picture window");
        true
    }

    /// Settles the windows that moved, once no mouse button is down.
    fn wait_for_mouse() {
        if WAITING.get() {
            return;
        }
        let Some(timer_class) = AnyClass::get(c"NSTimer") else {
            return;
        };
        WAITING.set(true);
        let block = RcBlock::new(|timer: NonNull<AnyObject>| {
            // SAFETY: on the main thread, where the timer runs.
            unsafe {
                let Some(event) = AnyClass::get(c"NSEvent") else {
                    return;
                };
                let buttons: usize = msg_send![event, pressedMouseButtons];
                if buttons != 0 {
                    return;
                }
                let _: () = msg_send![timer.as_ref(), invalidate];
                WAITING.set(false);
                let moved = MOVED.with_borrow_mut(std::mem::take);
                for window in moved.iter().filter_map(Weak::load) {
                    let visible: Bool = msg_send![&*window, isVisible];
                    if visible.as_bool() {
                        settle(&window, true);
                        shadow_again(&window);
                    }
                }
            }
        });
        // SAFETY: the run loop keeps the timer, and the timer the block.
        unsafe {
            let _: *mut AnyObject = msg_send![
                timer_class,
                scheduledTimerWithTimeInterval: DRAG_CHECK,
                repeats: true,
                block: &*block
            ];
        }
    }

    /// Moves the window into its corner, sliding it there if `slide`.
    unsafe fn settle(window: &AnyObject, slide: bool) {
        let frame: NSRect = msg_send![window, frame];
        let mut screen: *mut AnyObject = msg_send![window, screen];
        if screen.is_null() {
            screen = screen_under(frame);
        }
        let Some(screen) = screen.as_ref() else {
            return;
        };
        let room: NSRect = msg_send![screen, visibleFrame];
        let rect = |r: NSRect| [r.origin.x, r.origin.y, r.size.width, r.size.height];
        let target = settled(rect(frame), rect(room));
        let here = rect(frame);
        if here.iter().zip(target).all(|(a, b)| (a - b).abs() < 0.5) {
            return;
        }
        let id = window as *const AnyObject as usize;
        let sliding_there = SLIDE.with_borrow(|slide| {
            slide.is_some_and(|(window, to, when)| {
                window == id && to == target && when.elapsed() < SLIDING
            })
        });
        if sliding_there {
            return;
        }
        SLIDE.set(Some((id, target, Instant::now())));
        let [x, y, width, height] = target;
        let to = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        if slide {
            let animator: *mut AnyObject = msg_send![window, animator];
            if let Some(animator) = animator.as_ref() {
                let _: () = msg_send![animator, setFrame: to, display: true];
                return;
            }
        }
        let _: () = msg_send![window, setFrame: to, display: true];
    }

    /// The screen `frame`'s middle is on, for a window AppKit has not put on
    /// one yet; or else the one with the menu bar.
    unsafe fn screen_under(frame: NSRect) -> *mut AnyObject {
        let Some(screen_class) = AnyClass::get(c"NSScreen") else {
            return std::ptr::null_mut();
        };
        let middle = (
            frame.origin.x + frame.size.width / 2.,
            frame.origin.y + frame.size.height / 2.,
        );
        let screens: *mut AnyObject = msg_send![screen_class, screens];
        if let Some(screens) = screens.as_ref() {
            let count: usize = msg_send![screens, count];
            for index in 0..count {
                let screen: *mut AnyObject = msg_send![screens, objectAtIndex: index];
                let Some(screen) = screen.as_ref() else {
                    continue;
                };
                let area: NSRect = msg_send![screen, frame];
                let inside = middle.0 >= area.origin.x
                    && middle.0 < area.origin.x + area.size.width
                    && middle.1 >= area.origin.y
                    && middle.1 < area.origin.y + area.size.height;
                if inside {
                    return screen as *const AnyObject as *mut AnyObject;
                }
            }
        }
        // The first screen is the one with the menu bar, whichever has focus.
        let screens: *mut AnyObject = msg_send![screen_class, screens];
        match screens.as_ref() {
            Some(screens) => msg_send![screens, firstObject],
            None => std::ptr::null_mut(),
        }
    }
}

#[cfg(target_os = "macos")]
pub use native::watch;

#[cfg(not(target_os = "macos"))]
pub fn watch() {}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: [f64; 4] = [0., 80., 1440., 795.];

    #[test]
    fn goes_to_the_nearest_corner_a_margin_in() {
        // Bottom right, flush with the edges as Chromium leaves it.
        let frame = [1440. - 400., 80., 400., 225.];
        assert_eq!(
            settled(frame, ROOM),
            [1440. - MARGIN - 400., 80. + MARGIN, 400., 225.]
        );
        // Dropped near the top left.
        let frame = [30., 600., 400., 225.];
        assert_eq!(
            settled(frame, ROOM),
            [MARGIN, 80. + 795. - MARGIN - 225., 400., 225.]
        );
    }

    #[test]
    fn a_window_too_large_shrinks_keeping_its_shape() {
        let frame = [0., 0., 1600., 900.];
        let [_, _, width, height] = settled(frame, ROOM);
        assert!(height <= 795. - 2. * MARGIN + 1e-9);
        assert!((width / height - 16. / 9.).abs() < 1e-9);
    }

    #[test]
    fn settled_stays_settled() {
        let once = settled([700., 300., 320., 180.], ROOM);
        assert_eq!(settled(once, ROOM), once);
    }
}
