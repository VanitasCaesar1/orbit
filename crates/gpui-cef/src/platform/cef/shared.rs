//! State shared between CEF's callbacks and gpui's rendering.
//!
//! CEF runs with `external_message_pump` and a single-threaded message loop, so
//! `RenderHandler` and friends are called on the same main thread as gpui.
//! `Rc<RefCell<_>>` is therefore enough — and in fact preferable, since
//! `CVPixelBuffer` is not `Send`.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use cef::{Browser, BrowserHost, ImplBrowser};
use gpui::{px, size, Bounds, CursorStyle, Pixels, RenderImage, Size};

thread_local! {
    /// See `Runtime::reserve_shortcuts`.
    static EVERY_PAGE_SHORTCUTS: RefCell<Vec<gpui::Keystroke>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn set_every_page_shortcuts(shortcuts: Vec<gpui::Keystroke>) {
    EVERY_PAGE_SHORTCUTS.with(|every_page| *every_page.borrow_mut() = shortcuts);
}

thread_local! {
    /// See `Runtime::reserve_until_typing`.
    static UNTIL_TYPING_SHORTCUTS: RefCell<Vec<gpui::Keystroke>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn set_until_typing_shortcuts(shortcuts: Vec<gpui::Keystroke>) {
    UNTIL_TYPING_SHORTCUTS.with(|until_typing| *until_typing.borrow_mut() = shortcuts);
}

pub(crate) fn has_until_typing_shortcuts() -> bool {
    UNTIL_TYPING_SHORTCUTS.with(|until_typing| !until_typing.borrow().is_empty())
}

/// A key went to a field on a page: the keys held back until then are the
/// page's again.
pub(crate) fn typed_into_a_page() {
    set_until_typing_shortcuts(Vec::new());
}

/// The most recent frame handed over by CEF.
pub(crate) enum Frame {
    /// From `on_accelerated_paint`: a GPU texture referenced in place.
    Accelerated(core_video::pixel_buffer::CVPixelBuffer),
    /// From `on_paint`: BGRA pixels copied on the CPU.
    Cpu(Arc<RenderImage>),
}

/// One layer's worth of frame bookkeeping. CEF paints the page and any popup
/// (a `<select>` dropdown, say) as separate layers, and each needs the same
/// "latest frame plus the texture gpui should now release" handling.
#[derive(Default)]
struct FrameSlot {
    frame: RefCell<Option<Frame>>,
    stale_cpu: RefCell<Option<Arc<RenderImage>>>,
}

impl FrameSlot {
    fn put(&self, frame: Frame) {
        // If the outgoing frame was a CPU one, it has to be dropped from gpui's
        // texture cache, so remember it.
        if let Some(Frame::Cpu(old)) = self.frame.replace(Some(frame)) {
            *self.stale_cpu.borrow_mut() = Some(old);
        }
    }

    fn clear(&self) {
        if let Some(Frame::Cpu(old)) = self.frame.replace(None) {
            *self.stale_cpu.borrow_mut() = Some(old);
        }
    }

    fn take_stale(&self) -> Option<Arc<RenderImage>> {
        self.stale_cpu.borrow_mut().take()
    }
}

/// Shared state for one webview.
pub(crate) struct Shared {
    /// The rect gpui laid this out at, in window space. Used to translate mouse
    /// positions into view space.
    bounds: Cell<Bounds<Pixels>>,
    /// Windowed: a size CEF's view is kept at (at least) while set, whatever
    /// gpui lays it out at. See `Webview::hold_size`.
    held_size: Cell<Option<Size<Pixels>>>,
    /// Windowed: a rounded rect gpui draws over the page, its corner radius,
    /// and how much of the page shows through it. See `Webview::set_overlay`.
    overlay: Cell<Option<(Bounds<Pixels>, f32, f32)>>,
    /// Smaller holes for gpui to draw in, each a rounded rect: the bubbles
    /// of extensions. See `Webview::set_overlay_spots`.
    spots: RefCell<Vec<(Bounds<Pixels>, f32)>>,
    /// The logical size (DIP) gpui laid the view out at.
    view_size: Cell<Size<Pixels>>,
    /// The logical size reported by `RenderHandler::get_view_rect`. Trails
    /// `view_size`: it only changes when a resize is handed to CEF.
    reported_size: Cell<Size<Pixels>>,
    /// The scale factor reported by `RenderHandler::get_screen_info`.
    scale_factor: Cell<f32>,
    /// The latest frame of the page itself.
    view: FrameSlot,
    /// The latest frame of the popup layer, and where to draw it.
    popup: FrameSlot,
    popup_visible: Cell<bool>,
    popup_rect: Cell<Bounds<Pixels>>,
    /// Set when a new frame arrives; the pump picks this up and calls `notify()`.
    dirty: Cell<bool>,
    /// Set when `view_size` changed; the pump picks this up and calls
    /// `was_resized()`.
    resized: Cell<bool>,
    /// Page title and URL.
    title: RefCell<String>,
    url: RefCell<String>,
    /// Whether a page is loading, as reported by CEF's `LoadHandler`.
    is_loading: Cell<bool>,
    /// Whether what shows is broken: its load failed, or its process ended.
    /// Until it loads again, a page held in place may load it again.
    broken: Cell<bool>,
    /// Whether history navigation is possible.
    can_go_back: Cell<bool>,
    can_go_forward: Cell<bool>,
    /// The cursor the page wants, as reported by CEF's `OnCursorChange`.
    cursor: Cell<CursorStyle>,
    /// The text the OS IME is currently composing. The page owns the real text;
    /// this mirror exists only so the IME has something coherent to ask about.
    composition: RefCell<String>,
    /// Where CEF says the composition is on screen, in the webview's own
    /// coordinate space. Used to place the candidate window.
    composition_bounds: RefCell<Vec<Bounds<Pixels>>>,
    /// Whether the first frame has arrived, purely so the log can confirm the
    /// pipeline is alive.
    received_frame: Cell<bool>,
    /// The browser, kept here so the message pump can reach `BrowserHost`
    /// without borrowing gpui's `App`.
    browser: RefCell<Option<Browser>>,
    /// Messages the page posted, waiting for the pump to emit them.
    messages: RefCell<Vec<String>>,
    /// Everything else the application should hear, in the same way.
    events: RefCell<Vec<crate::WebviewEvent>>,
    /// The webview is letting go of the browser, so `do_close` should finish
    /// it off rather than ask the application.
    closing: Cell<bool>,
    /// What a popup of this browser's takes after it: the same right-click
    /// menu and keyboard shortcuts.
    popup_template: RefCell<Option<super::PopupTemplate>>,
    /// Set on a popup: the page that opened it, its seed still waiting.
    popup_seed: RefCell<Option<super::PopupSeed>>,
    /// Popups of this page CEF is still creating, by its id for them.
    creating_popups: RefCell<std::collections::HashMap<i32, std::rc::Weak<Shared>>>,
    /// See `Webview::target_id`, and the session that finds it out.
    target_id: RefCell<Option<String>>,
    target_observer: RefCell<Option<cef::Registration>>,
    /// The page's icon, decoded to BGRA, once CEF has downloaded it.
    favicon: RefCell<Option<Arc<RenderImage>>>,
    /// Bumped per favicon download, so a slow download for the previous page
    /// cannot replace the icon of the current one.
    favicon_request: Cell<u64>,
    /// The page's background color as 0xRRGGBB, sampled from the edge of the
    /// latest frame. Fills the gap while a resize is catching up.
    backdrop: Cell<u32>,
    /// Windowed: when the page's veil lifts. A browser shows blank white
    /// before its first document is in, and for a moment after: a new tab
    /// flashed white in a dark window before a dark site painted. The page
    /// is kept out of sight until then, with what is behind it showing.
    veil: Cell<Option<std::time::Instant>>,
    /// When the pump last asked CEF for a frame, to pace begin-frames.
    last_begin_frame: Cell<Option<std::time::Instant>>,
    /// The resize handed to CEF that it has not delivered a frame for yet:
    /// the frame size in device pixels, and when it was asked for. While set,
    /// no other resize is sent and the pump drives CEF's pipeline faster.
    resize_in_flight: Cell<Option<((usize, usize), std::time::Instant)>>,
    /// A wrong-size frame arrived during a resize; ask CEF to capture again.
    capture_refresh_wanted: Cell<bool>,
    /// When CEF was last asked to capture again, to pace those requests.
    last_capture_refresh: Cell<Option<std::time::Instant>>,
    /// Copies accelerated frames out of CEF's surface pool. Made on first use.
    copier: RefCell<Option<super::copy::SurfaceCopier>>,
    /// Windowed mode: CEF's own view, and changes to it waiting for the pump
    /// (see `apply_native`).
    native_view: Cell<Option<super::native::NativeView>>,
    native_frame_dirty: Cell<bool>,
    native_hidden: Cell<Option<bool>>,
    native_keyboard: Cell<Option<bool>>,
    /// Windowed mode: the gpui view of the window the page was last laid out
    /// in, while that is not the window its view is in yet.
    native_parent: Cell<Option<usize>>,
    /// The window the page was last laid out in, to hand it shortcuts and
    /// focus. `None` until the first layout.
    window: Cell<Option<gpui::AnyWindowHandle>>,
    /// Windowed mode: the application's shortcuts, taken from the page before
    /// it sees them, and the ones pressed since the pump last ran.
    reserved_shortcuts: RefCell<Vec<gpui::Keystroke>>,
    /// See [`crate::WebviewOptions::message_source`].
    message_source: RefCell<Option<String>>,
    pending_shortcuts: RefCell<Vec<gpui::Keystroke>>,
    /// The page's view when it is WebKit's and not Chromium's.
    webkit: Cell<Option<super::webkit::WebKitPage>>,
    /// Whether a video of the WebKit page floats, as the page's float script
    /// last said.
    webkit_floating: Cell<bool>,
    /// When the WebKit page was last asked to float a video, until it does
    /// or is asked to put it back.
    webkit_float_asked: Cell<Option<std::time::Instant>>,
    /// Windowed mode: a click moved the keyboard into the page.
    page_got_focus: Cell<bool>,
    /// This page's own number, never given to another: see [`Self::page_id`].
    page_id: u64,
}

impl Shared {
    pub(crate) fn new(url: String) -> Rc<Self> {
        static NEXT_PAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let page_id = NEXT_PAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Rc::new(Self {
            page_id,
            bounds: Cell::new(Bounds::default()),
            held_size: Cell::new(None),
            overlay: Cell::new(None),
            spots: RefCell::new(Vec::new()),
            // CEF rejects a zero-sized view, so start out non-zero.
            view_size: Cell::new(size(px(800.), px(600.))),
            reported_size: Cell::new(size(px(800.), px(600.))),
            scale_factor: Cell::new(1.),
            view: FrameSlot::default(),
            popup: FrameSlot::default(),
            popup_visible: Cell::new(false),
            popup_rect: Cell::new(Bounds::default()),
            dirty: Cell::new(false),
            resized: Cell::new(false),
            title: RefCell::new(String::new()),
            url: RefCell::new(url),
            is_loading: Cell::new(false),
            broken: Cell::new(false),
            can_go_back: Cell::new(false),
            can_go_forward: Cell::new(false),
            cursor: Cell::new(CursorStyle::Arrow),
            composition: RefCell::new(String::new()),
            composition_bounds: RefCell::new(Vec::new()),
            received_frame: Cell::new(false),
            browser: RefCell::new(None),
            messages: RefCell::new(Vec::new()),
            events: RefCell::new(Vec::new()),
            closing: Cell::new(false),
            popup_template: RefCell::new(None),
            popup_seed: RefCell::new(None),
            creating_popups: RefCell::new(Default::default()),
            target_id: RefCell::new(None),
            target_observer: RefCell::new(None),
            favicon: RefCell::new(None),
            favicon_request: Cell::new(0),
            backdrop: Cell::new(0xffffff),
            veil: Cell::new(None),
            last_begin_frame: Cell::new(None),
            resize_in_flight: Cell::new(None),
            capture_refresh_wanted: Cell::new(false),
            last_capture_refresh: Cell::new(None),
            copier: RefCell::new(None),
            native_view: Cell::new(None),
            webkit: Cell::new(None),
            webkit_floating: Cell::new(false),
            webkit_float_asked: Cell::new(None),
            native_frame_dirty: Cell::new(false),
            native_hidden: Cell::new(None),
            native_keyboard: Cell::new(None),
            native_parent: Cell::new(None),
            window: Cell::new(None),
            reserved_shortcuts: RefCell::new(Vec::new()),
            message_source: RefCell::new(None),
            pending_shortcuts: RefCell::new(Vec::new()),
            page_got_focus: Cell::new(false),
        })
    }

    /// Queue a message the page posted; the pump emits it on its next pass.
    /// Keeps the DevTools session open until the page's target id arrives.
    pub(crate) fn set_target_observer(&self, observer: Option<cef::Registration>) {
        *self.target_observer.borrow_mut() = observer;
    }

    pub(crate) fn set_target_id(&self, target: String) {
        *self.target_id.borrow_mut() = Some(target);
        self.mark_dirty();
    }

    pub(crate) fn target_id(&self) -> Option<String> {
        self.target_id.borrow().clone()
    }

    /// Ends the DevTools session once it has answered. From the pump, since
    /// dropping it inside CEF's callback would not be safe.
    pub(crate) fn end_target_session(&self) {
        if self.target_id.borrow().is_some() {
            self.target_observer.borrow_mut().take();
        }
    }

    pub(crate) fn push_message(&self, message: String) {
        self.messages.borrow_mut().push(message);
        self.dirty.set(true);
    }

    /// The messages posted since the last call.
    pub(crate) fn take_messages(&self) -> Vec<String> {
        std::mem::take(&mut *self.messages.borrow_mut())
    }

    /// Queues an event; the pump emits it on its next pass, with gpui's App
    /// free to be borrowed.
    pub(crate) fn push_event(&self, event: crate::WebviewEvent) {
        self.events.borrow_mut().push(event);
        self.dirty.set(true);
        super::pump::schedule(0.);
    }

    pub(crate) fn take_events(&self) -> Vec<crate::WebviewEvent> {
        std::mem::take(&mut *self.events.borrow_mut())
    }

    pub(crate) fn set_closing(&self) {
        self.closing.set(true);
    }

    /// Closes the browser for good, once, for quitting.
    pub(crate) fn close_for_quit(&self) {
        if !self.closing.replace(true) {
            if let Some(host) = self.host() {
                use cef::ImplBrowserHost as _;
                host.close_browser(1);
            }
        }
    }

    /// The browser's id, or zero before it exists.
    /// A number for this page alone, for work that outlives it (a download
    /// under way, say) to find it by. Unlike its address, which the next
    /// page may be given, no other page ever has it.
    pub(crate) fn page_id(&self) -> u64 {
        self.page_id
    }

    pub(crate) fn browser_id(&self) -> i32 {
        self.browser
            .borrow()
            .as_ref()
            .map_or(0, |browser| browser.identifier())
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.get()
    }

    pub(crate) fn set_popup_template(&self, template: super::PopupTemplate) {
        *self.popup_template.borrow_mut() = Some(template);
    }

    pub(crate) fn popup_template(&self) -> Option<super::PopupTemplate> {
        self.popup_template.borrow().clone()
    }

    pub(crate) fn set_popup_seed(&self, seed: super::PopupSeed) {
        *self.popup_seed.borrow_mut() = Some(seed);
    }

    pub(crate) fn popup_creating(&self, id: i32, popup: &Rc<Shared>) {
        self.creating_popups
            .borrow_mut()
            .insert(id, Rc::downgrade(popup));
    }

    pub(crate) fn popup_created(&self, id: i32) {
        self.creating_popups.borrow_mut().remove(&id);
    }

    pub(crate) fn abort_popup(&self, id: i32) {
        let popup = self.creating_popups.borrow_mut().remove(&id);
        if let Some(popup) = popup.and_then(|popup| popup.upgrade()) {
            drop(popup.take_popup_seed());
        }
    }

    pub(crate) fn take_popup_seed(&self) -> Option<super::PopupSeed> {
        self.popup_seed.borrow_mut().take()
    }

    /// gpui's view the page is in, to put a popup in too.
    pub(crate) fn native_parent_view(&self) -> Option<*mut std::ffi::c_void> {
        self.native_view.get().map(|view| view.host_ptr())
    }

    /// Called from gpui's prepaint. Raises `resized` when the size changed.
    /// `parent` is the gpui view of the window laying the page out: a
    /// windowed page moves there if it is somewhere else.
    pub(crate) fn set_layout(
        &self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        parent: Option<*mut std::ffi::c_void>,
    ) {
        if let Some(view) = self.native_view.get() {
            if let Some(parent) = parent.filter(|parent| *parent != view.host_ptr()) {
                // In another window now. The move waits for the pump, like
                // every other view change; the frame follows it there.
                self.bounds.set(bounds);
                self.view_size.set(bounds.size);
                self.scale_factor.set(scale_factor);
                self.request_native_parent(parent);
                return;
            }
            // Windowed: CEF follows its view's frame by itself, so moving the
            // view is all there is to do. It moves now, in the frame gpui is
            // laying out, not on the pump's next tick: a page a tick behind
            // trails and jitters while the sidebar slides or the window
            // resizes. Chromium handles the frame change asynchronously, so
            // nothing calls back into gpui from here.
            self.bounds.set(bounds);
            self.apply_native_frame(view);
            self.view_size.set(bounds.size);
            self.scale_factor.set(scale_factor);
            return;
        }
        self.bounds.set(bounds);

        let new_size = size(
            px(f32::from(bounds.size.width).max(1.)),
            px(f32::from(bounds.size.height).max(1.)),
        );
        let old_size = self.view_size.get();
        // Ignore sub-pixel differences, so was_resized() is not called every frame.
        if (f32::from(old_size.width) - f32::from(new_size.width)).abs() >= 1.
            || (f32::from(old_size.height) - f32::from(new_size.height)).abs() >= 1.
            || (self.scale_factor.get() - scale_factor).abs() >= f32::EPSILON
        {
            self.view_size.set(new_size);
            self.scale_factor.set(scale_factor);
            log::debug!(target: "perf", "layout resized to {new_size:?} @{scale_factor}");
            self.resized.set(true);
            // Have the pump tell CEF right away rather than on its next tick:
            // during a live resize every frame of delay shows as the page
            // lagging the window. Not called directly from here, mid-layout:
            // CEF can spin the run loop inside was_resized(), and anything gpui
            // handles from there (macOS validating the menu bar, for one) finds
            // the App already borrowed and panics.
            super::pump::schedule(0.);
        }
    }

    pub(crate) fn set_browser(&self, browser: Browser) {
        *self.browser.borrow_mut() = Some(browser);
    }

    pub(crate) fn host(&self) -> Option<BrowserHost> {
        self.browser
            .borrow()
            .as_ref()
            .and_then(|browser| browser.host())
    }

    /// Windowed: keeps CEF's view at least `size`, or lets it follow gpui's
    /// layout again with `None`.
    pub(crate) fn hold_size(&self, size: Option<Size<Pixels>>) {
        if self.held_size.replace(size) != size {
            if let Some(view) = self.native_view.get() {
                self.apply_native_frame(view);
            }
        }
    }

    /// Windowed: cuts `overlay` out of the page for gpui to draw in.
    pub(crate) fn set_overlay(&self, overlay: Option<(Bounds<Pixels>, f32, f32)>) {
        if self.overlay.replace(overlay) != overlay {
            log::debug!(target: "input", "overlay {:?}, native view {}", overlay.map(|o| o.0), self.native_view.get().is_some());
            if let Some(view) = self.native_view.get() {
                self.apply_native_frame(view);
            }
        }
    }

    /// Windowed: cuts each of `spots` out of the page too.
    pub(crate) fn set_overlay_spots(&self, spots: Vec<(Bounds<Pixels>, f32)>) {
        if *self.spots.borrow() == spots {
            return;
        }
        *self.spots.borrow_mut() = spots;
        if let Some(view) = self.native_view.get() {
            self.apply_native_frame(view);
        }
    }

    pub(crate) fn set_corner_radius(&self, radius: f32) {
        if let Some(view) = self.native_view.get() {
            view.set_corner_radius(radius);
        }
    }

    /// Moves the native view to the laid-out bounds. It skips frames it is
    /// already at.
    fn apply_native_frame(&self, view: super::native::NativeView) {
        // The sidebar's hole, with the page faint in it, or else the spots,
        // with none of the page in them.
        let holes: Vec<_> = match self.overlay.get() {
            Some(overlay) => vec![overlay],
            None => {
                let spots = self.spots.borrow();
                spots
                    .iter()
                    .map(|(bounds, radius)| (*bounds, *radius, 0.))
                    .collect()
            }
        };
        view.set_frame(self.bounds.get(), self.held_size.get(), &holes);
    }

    pub(crate) fn bounds(&self) -> Bounds<Pixels> {
        self.bounds.get()
    }

    pub(crate) fn view_size(&self) -> Size<Pixels> {
        self.view_size.get()
    }

    pub(crate) fn scale_factor(&self) -> f32 {
        self.scale_factor.get()
    }

    pub(crate) fn put_frame(&self, frame: Frame) {
        // One line in the log is enough to tell which path is live.
        if !self.received_frame.replace(true) {
            match &frame {
                Frame::Accelerated(buffer) => log::info!(
                    "first frame via shared IOSurface: {}x{}",
                    buffer.get_width(),
                    buffer.get_height()
                ),
                Frame::Cpu(image) => {
                    let size = image.size(0);
                    log::info!(
                        "first frame via CPU copy: {}x{} (accelerated path unavailable)",
                        size.width.0,
                        size.height.0
                    )
                }
            }
        }

        self.view.put(frame);
        self.dirty.set(true);
    }

    /// The popup layer CEF paints for `<select>` dropdowns and the like.
    pub(crate) fn put_popup_frame(&self, frame: Frame) {
        log::debug!("popup frame");
        self.popup.put(frame);
        self.dirty.set(true);
    }

    pub(crate) fn set_popup_visible(&self, visible: bool) {
        log::debug!("popup {}", if visible { "shown" } else { "hidden" });
        self.popup_visible.set(visible);
        if !visible {
            // Keeping the last frame around would leave a ghost dropdown behind.
            self.popup.clear();
        }
        self.dirty.set(true);
    }

    /// Where the popup goes, in the webview's own coordinate space.
    pub(crate) fn set_popup_rect(&self, rect: Bounds<Pixels>) {
        log::debug!("popup rect {rect:?}");
        self.popup_rect.set(rect);
        self.dirty.set(true);
    }

    pub(crate) fn with_frame<R>(&self, f: impl FnOnce(Option<&Frame>) -> R) -> R {
        f(self.view.frame.borrow().as_ref())
    }

    /// Runs `f` with the popup frame and its rect, but only while it is showing.
    pub(crate) fn with_popup<R>(&self, f: impl FnOnce(Option<(&Frame, Bounds<Pixels>)>) -> R) -> R {
        if !self.popup_visible.get() {
            return f(None);
        }
        let rect = self.popup_rect.get();
        f(self
            .popup
            .frame
            .borrow()
            .as_ref()
            .map(|frame| (frame, rect)))
    }

    /// Takes the stale frames that gpui should release from its texture cache.
    pub(crate) fn take_stale_cpu_frames(&self) -> Vec<Arc<RenderImage>> {
        [self.view.take_stale(), self.popup.take_stale()]
            .into_iter()
            .flatten()
            .collect()
    }

    pub(crate) fn take_dirty(&self) -> bool {
        self.dirty.replace(false)
    }

    /// Windowed mode: CEF's own view of the page.
    pub(crate) fn native_page_ptr(&self) -> Option<*mut std::ffi::c_void> {
        self.native_view.get().map(|view| view.page_ptr())
    }

    /// Whether the page has history to go to, forward or back.
    pub(crate) fn can_navigate(&self, forward: bool) -> bool {
        self.browser.borrow().as_ref().is_some_and(|browser| {
            let can = if forward {
                browser.can_go_forward()
            } else {
                browser.can_go_back()
            };
            can != 0
        })
    }

    /// Goes forward or back in the page's history, if it can. Says whether
    /// it went.
    pub(crate) fn navigate_history(&self, forward: bool) -> bool {
        if !self.can_navigate(forward) {
            return false;
        }
        if let Some(browser) = self.browser.borrow().as_ref() {
            if forward {
                browser.go_forward();
            } else {
                browser.go_back();
            }
        }
        true
    }

    /// Windowed mode: gives up CEF's view, for good.
    pub(crate) fn take_native_view(&self) -> Option<super::native::NativeView> {
        self.native_view.take()
    }

    /// Windowed mode: adopts CEF's view.
    pub(crate) fn set_native_view(&self, view: super::native::NativeView) {
        self.native_view.set(Some(view));
        self.native_frame_dirty.set(true);
        super::pump::schedule(0.);
    }

    pub(crate) fn is_windowed(&self) -> bool {
        self.native_view.get().is_some()
    }

    /// Hides the windowed page's view straight away, for a closing tab: there
    /// is no later pump tick for it once the webview is gone.
    pub(crate) fn hide_native_view_now(&self) {
        // Left in place: closing the browser still needs it (`do_close`).
        if let Some(view) = self.native_view.get() {
            view.set_hidden(true);
        }
    }

    pub(crate) fn request_native_hidden(&self, hidden: bool) {
        self.native_hidden.set(Some(hidden));
        super::pump::schedule(0.);
    }

    /// Windowed: moves the page into the window whose gpui view is `parent`
    /// on the pump's next pass.
    pub(crate) fn request_native_parent(&self, parent: *mut std::ffi::c_void) {
        let current = self.native_view.get().map(|view| view.host_ptr());
        let wanted = (current != Some(parent)).then_some(parent as usize);
        self.native_parent.set(wanted);
        if wanted.is_some() {
            self.native_frame_dirty.set(true);
            super::pump::schedule(0.);
        }
    }

    /// Whether a move to another window is still waiting for the pump.
    pub(crate) fn native_parent_pending(&self) -> bool {
        self.native_parent.get().is_some()
    }

    pub(crate) fn set_window(&self, window: gpui::AnyWindowHandle) {
        self.window.set(Some(window));
    }

    pub(crate) fn window(&self) -> Option<gpui::AnyWindowHandle> {
        self.window.get()
    }

    /// Windowed: whether the page's own view has the keyboard, so that
    /// Chromium takes keys straight from AppKit.
    pub(crate) fn page_has_keyboard(&self) -> bool {
        self.native_view
            .get()
            .is_some_and(|view| view.has_keyboard())
    }

    pub(crate) fn request_native_keyboard(&self, page: bool) {
        self.native_keyboard.set(Some(page));
        super::pump::schedule(0.);
    }

    /// Applies view changes queued from gpui callbacks. Runs from the pump,
    /// with gpui's App unborrowed, because AppKit and Chromium can call back
    /// into the app from inside these.
    pub(crate) fn apply_native(&self) {
        let Some(mut view) = self.native_view.get() else {
            return;
        };
        if let Some(parent) = self.native_parent.take() {
            view.move_to(parent as *mut std::ffi::c_void);
            self.native_view.set(Some(view));
        }
        if self.native_frame_dirty.replace(false) {
            self.apply_native_frame(view);
        }
        if let Some(hidden) = self.native_hidden.take() {
            view.set_hidden(hidden);
        }
        if self
            .veil
            .get()
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            self.veil.set(None);
            view.set_veiled(false);
        }
        if let Some(page) = self.native_keyboard.take() {
            view.take_keyboard(page);
        }
    }

    pub(crate) fn set_reserved_shortcuts(&self, shortcuts: Vec<gpui::Keystroke>) {
        *self.reserved_shortcuts.borrow_mut() = shortcuts;
    }

    pub(crate) fn reserved_shortcuts(&self) -> Vec<gpui::Keystroke> {
        self.reserved_shortcuts.borrow().clone()
    }

    pub(crate) fn set_message_source(&self, source: Option<String>) {
        *self.message_source.borrow_mut() = source;
    }

    pub(crate) fn message_source(&self) -> Option<String> {
        self.message_source.borrow().clone()
    }

    pub(crate) fn is_reserved_shortcut(&self, keystroke: &gpui::Keystroke) -> bool {
        let matches = |reserved: &gpui::Keystroke| {
            reserved.modifiers == keystroke.modifiers && reserved.key == keystroke.key
        };
        self.reserved_shortcuts.borrow().iter().any(matches)
            || EVERY_PAGE_SHORTCUTS.with(|shortcuts| shortcuts.borrow().iter().any(matches))
            || UNTIL_TYPING_SHORTCUTS.with(|shortcuts| shortcuts.borrow().iter().any(matches))
    }

    pub(crate) fn push_shortcut(&self, keystroke: gpui::Keystroke) {
        self.pending_shortcuts.borrow_mut().push(keystroke);
        // Handed to gpui by the pump, which may be ticking slowly while idle.
        super::pump::schedule(0.);
    }

    pub(crate) fn take_shortcuts(&self) -> Vec<gpui::Keystroke> {
        std::mem::take(&mut *self.pending_shortcuts.borrow_mut())
    }

    pub(crate) fn set_page_got_focus(&self) {
        self.page_got_focus.set(true);
        super::pump::schedule(0.);
    }

    pub(crate) fn take_page_got_focus(&self) -> bool {
        self.page_got_focus.replace(false)
    }

    /// Copies a CEF frame into a buffer that stays valid after the paint
    /// callback returns. See [`super::copy`].
    pub(crate) fn copy_accelerated_frame(
        &self,
        source: &core_video::pixel_buffer::CVPixelBuffer,
    ) -> Result<core_video::pixel_buffer::CVPixelBuffer, String> {
        let mut copier = self.copier.borrow_mut();
        let copier = match copier.as_mut() {
            Some(copier) => copier,
            None => copier.insert(super::copy::SurfaceCopier::new()?),
        };
        copier.copy(source)
    }

    /// The size `get_view_rect` reports to CEF.
    pub(crate) fn reported_size(&self) -> Size<Pixels> {
        self.reported_size.get()
    }

    /// Whether to hand CEF a resize now. If so, the reported size moves to the
    /// laid-out size and the resize counts as in flight until a frame at that
    /// size arrives.
    ///
    /// One resize at a time, mirroring CEF's own resize hold: after a resize
    /// it queues further ones until a frame at the new size arrives. Sending
    /// only the latest size once that frame is in skips the in-between sizes a
    /// drag passes through, and knowing which size is in flight is what lets
    /// [`Self::frame_arrived`] spot a capture at the wrong size.
    pub(crate) fn take_resize_to_send(&self) -> bool {
        if !self.resized.get() {
            return false;
        }
        if let Some((_, since)) = self.resize_in_flight.get() {
            // A frame that never comes (a page that paints nothing new, say)
            // must not hold resizing up forever.
            if since.elapsed() < std::time::Duration::from_millis(500) {
                return false;
            }
        }
        self.resized.set(false);
        let reported = self.view_size.get();
        self.reported_size.set(reported);
        let scale = self.scale_factor.get();
        // CEF expects ScaleToCeiledSize of the whole-DIP view rect.
        let device = |dips: Pixels| (f32::from(dips).round() * scale).ceil() as usize;
        self.resize_in_flight.set(Some((
            (device(reported.width), device(reported.height)),
            std::time::Instant::now(),
        )));
        true
    }

    /// Whether CEF still owes a frame for the resize in flight.
    pub(crate) fn resize_in_flight(&self) -> bool {
        self.resize_in_flight.get().is_some()
    }

    /// A page frame arrived at `width`x`height` device pixels. If it is the
    /// size the resize in flight asked for, that resize is done, and the next
    /// one (if the window kept moving) can go out straight away.
    pub(crate) fn frame_arrived(&self, width: usize, height: usize) {
        let Some(((want_width, want_height), _)) = self.resize_in_flight.get() else {
            return;
        };
        if want_width.abs_diff(width) <= 1 && want_height.abs_diff(height) <= 1 {
            self.resize_in_flight.set(None);
            if self.resized.get() {
                super::pump::schedule(0.);
            }
        } else {
            self.capture_refresh_wanted.set(true);
            super::pump::schedule(0.);
        }
    }

    /// Whether to ask CEF to capture the page again (`BrowserHost::invalidate`).
    ///
    /// This works around a CEF quirk: its capturer only switches to a new
    /// resolution after the renderer's first frame at the new size, so that
    /// frame is captured at the old size. CEF's resize hold waits for a frame
    /// at the new size, and on a page with nothing else changing no further
    /// capture happens: the hold, and with it every later resize, is stuck
    /// for good. Asking for a fresh capture produces the frame it waits for.
    /// Asked for when a wrong-size frame arrives mid-resize, and every 50ms
    /// while a resize is in flight in case no frame arrives at all.
    pub(crate) fn take_capture_refresh(&self) -> bool {
        let now = std::time::Instant::now();
        let stale = self.resize_in_flight.get().is_some()
            && self
                .last_capture_refresh
                .get()
                .is_none_or(|last| now.duration_since(last).as_millis() >= 50);
        if self.capture_refresh_wanted.replace(false) || stale {
            self.last_capture_refresh.set(Some(now));
            return true;
        }
        false
    }

    /// Whether a begin-frame is due, `interval` seconds after the last one.
    /// Records the frame when it is.
    pub(crate) fn begin_frame_due(&self, interval: f64) -> bool {
        let now = std::time::Instant::now();
        // A little slack, so timer jitter does not skip a whole frame.
        let due = self
            .last_begin_frame
            .get()
            .is_none_or(|last| now.duration_since(last).as_secs_f64() >= interval * 0.9);
        if due {
            self.last_begin_frame.set(Some(now));
        }
        due
    }

    /// Veils the page until `after` from now at the latest.
    pub(crate) fn veil(&self, after: std::time::Duration) {
        if let Some(view) = self.native_view.get() {
            view.set_veiled(true);
            self.veil.set(Some(std::time::Instant::now() + after));
            // The pump lifts it, so have it wake on time.
            super::pump::schedule(after.as_secs_f64());
        }
    }

    /// Brings the veil's lifting forward to `after` from now, if the page
    /// is veiled and that is sooner.
    pub(crate) fn lift_veil(&self, after: std::time::Duration) {
        let at = std::time::Instant::now() + after;
        if self.veil.get().is_some_and(|set| at < set) {
            self.veil.set(Some(at));
            super::pump::schedule(after.as_secs_f64());
        }
    }

    pub(crate) fn set_backdrop(&self, rgb: u32) {
        self.backdrop.set(rgb);
    }

    pub(crate) fn backdrop(&self) -> u32 {
        self.backdrop.get()
    }

    #[cfg(test)]
    pub(crate) fn take_resized(&self) -> bool {
        self.resized.replace(false)
    }

    pub(crate) fn set_title(&self, title: String) {
        *self.title.borrow_mut() = title;
        self.dirty.set(true);
    }

    /// Starts a favicon download and returns its ticket for
    /// [`Self::set_favicon`].
    pub(crate) fn next_favicon_request(&self) -> u64 {
        let ticket = self.favicon_request.get() + 1;
        self.favicon_request.set(ticket);
        ticket
    }

    /// The ticket of the latest download.
    pub(crate) fn current_favicon_request(&self) -> u64 {
        self.favicon_request.get()
    }

    /// Stores a downloaded icon, unless a newer download has started since.
    pub(crate) fn set_favicon(&self, ticket: u64, icon: Option<Arc<RenderImage>>) {
        if ticket != self.favicon_request.get() {
            return;
        }
        *self.favicon.borrow_mut() = icon;
        self.dirty.set(true);
    }

    pub(crate) fn favicon(&self) -> Option<Arc<RenderImage>> {
        self.favicon.borrow().clone()
    }

    pub(crate) fn set_url(&self, url: String) {
        *self.url.borrow_mut() = url;
        self.dirty.set(true);
    }

    pub(crate) fn set_load_state(&self, is_loading: bool, can_go_back: bool, can_go_forward: bool) {
        self.is_loading.set(is_loading);
        self.can_go_back.set(can_go_back);
        self.can_go_forward.set(can_go_forward);
        self.dirty.set(true);
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.is_loading.get()
    }

    pub(crate) fn can_go_back(&self) -> bool {
        self.can_go_back.get()
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        self.can_go_forward.get()
    }

    pub(crate) fn set_cursor(&self, cursor: CursorStyle) {
        if self.cursor.replace(cursor) != cursor {
            // The cursor is applied while painting, so a repaint has to happen.
            self.dirty.set(true);
        }
    }

    pub(crate) fn cursor(&self) -> CursorStyle {
        self.cursor.get()
    }

    /// Records the text the IME is composing, or clears it when `text` is empty.
    pub(crate) fn set_composition(&self, text: &str) {
        let mut composition = self.composition.borrow_mut();
        composition.clear();
        composition.push_str(text);
    }

    pub(crate) fn composition(&self) -> String {
        self.composition.borrow().clone()
    }

    /// The per-character rects CEF reports through `OnImeCompositionRangeChanged`.
    pub(crate) fn set_composition_bounds(&self, bounds: Vec<Bounds<Pixels>>) {
        *self.composition_bounds.borrow_mut() = bounds;
    }

    /// The rect covering `range` of the composition, in the webview's own
    /// coordinate space. Falls back to the whole composition when the range is
    /// out of step with what CEF last reported.
    pub(crate) fn composition_bounds(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<Bounds<Pixels>> {
        let bounds = self.composition_bounds.borrow();
        let slice = bounds.get(range).filter(|slice| !slice.is_empty());
        let slice = match slice {
            Some(slice) => slice,
            None if !bounds.is_empty() => &bounds[..],
            None => return None,
        };
        slice.iter().copied().reduce(|acc, rect| acc.union(&rect))
    }

    pub(crate) fn title(&self) -> String {
        self.title.borrow().clone()
    }

    pub(crate) fn url(&self) -> String {
        self.url.borrow().clone()
    }

    /// See `broken`.
    pub(crate) fn set_broken(&self, broken: bool) {
        self.broken.set(broken);
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.broken.get()
    }

    /// Has the pump repaint the application soon, for state kept outside
    /// this struct (see `media`).
    /// Makes this a WebKit page.
    pub(crate) fn set_webkit(&self, page: super::webkit::WebKitPage) {
        self.webkit.set(Some(page));
    }

    /// The WebKit page this is, if it is one.
    pub(crate) fn webkit(&self) -> Option<super::webkit::WebKitPage> {
        self.webkit.get()
    }

    /// Gives up the WebKit page, for good.
    pub(crate) fn take_webkit(&self) -> Option<super::webkit::WebKitPage> {
        self.webkit.take()
    }

    /// Takes in what a WebKit page shows now: its title, its address, and
    /// whether it is loading and can go back or forward. WebKit has no
    /// handler to call with these as Chromium does, so they are looked at
    /// on every pass of the pump, which is cheap, and only a change is
    /// passed on.
    pub(crate) fn follow_webkit(&self) {
        let Some(page) = self.webkit.get() else {
            return;
        };
        let now = page.state();
        if now.title != *self.title.borrow() {
            self.set_title(now.title);
        }
        if now.url != *self.url.borrow() && !now.url.is_empty() {
            self.set_url(now.url);
        }
        super::webkit_icon::follow(self, &self.url.borrow().clone());
        let before = (
            self.is_loading.get(),
            self.can_go_back.get(),
            self.can_go_forward.get(),
        );
        if before != (now.loading, now.can_go_back, now.can_go_forward) {
            self.set_load_state(now.loading, now.can_go_back, now.can_go_forward);
        }
    }

    /// What the WebKit page's float script says.
    pub(crate) fn set_webkit_floating(&self, floating: bool) {
        if floating {
            self.webkit_float_asked.set(None);
        }
        self.webkit_floating.set(floating);
    }

    pub(crate) fn webkit_floating(&self) -> bool {
        self.webkit_floating.get()
    }

    /// The WebKit page was asked to float a video (`Some`), or to put it
    /// back (`None`).
    pub(crate) fn set_webkit_float_asked(&self, at: Option<std::time::Instant>) {
        self.webkit_float_asked.set(at);
    }

    pub(crate) fn webkit_float_asked(&self) -> Option<std::time::Instant> {
        self.webkit_float_asked.get()
    }

    pub(crate) fn mark_dirty(&self) {
        self.dirty.set(true);
        super::pump::schedule(0.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, Bounds};

    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    #[test]
    fn one_resize_in_flight_at_a_time() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 2., None);
        assert!(shared.take_resize_to_send());
        assert_eq!(shared.reported_size(), size(px(640.), px(480.)));
        assert!(shared.resize_in_flight());

        // The window keeps moving before CEF has painted the first size.
        shared.set_layout(bounds(0., 0., 700., 500.), 2., None);
        assert!(!shared.take_resize_to_send());
        assert_eq!(shared.reported_size(), size(px(640.), px(480.)));

        // A frame at the size in flight, in device pixels, lets the next go.
        shared.frame_arrived(1280, 960);
        assert!(!shared.resize_in_flight());
        assert!(shared.take_resize_to_send());
        assert_eq!(shared.reported_size(), size(px(700.), px(500.)));
    }

    #[test]
    fn a_wrong_size_frame_mid_resize_asks_for_a_fresh_capture() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 2., None);
        assert!(shared.take_resize_to_send());
        // Taken once for the resize itself (nothing captured yet).
        assert!(shared.take_capture_refresh());

        // CEF's capturer still delivers the old size: still in flight, and
        // a fresh capture is wanted.
        shared.frame_arrived(1600, 1200);
        assert!(shared.resize_in_flight());
        assert!(shared.take_capture_refresh());
        assert!(!shared.take_capture_refresh());
    }

    #[test]
    fn no_capture_refresh_without_a_resize() {
        let shared = Shared::new("about:blank".into());
        shared.frame_arrived(800, 600);
        assert!(!shared.take_capture_refresh());
    }

    #[test]
    fn first_layout_is_a_resize() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 1., None);

        assert!(shared.take_resized());
        assert_eq!(shared.view_size(), size(px(640.), px(480.)));
        // Taking it clears it.
        assert!(!shared.take_resized());
    }

    #[test]
    fn sub_pixel_jitter_does_not_resize() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 1., None);
        assert!(shared.take_resized());

        // Layout rounding must not make us call was_resized() every frame.
        shared.set_layout(bounds(0., 0., 640.4, 480.4), 1., None);
        assert!(!shared.take_resized());

        shared.set_layout(bounds(0., 0., 642., 480.), 1., None);
        assert!(shared.take_resized());
    }

    #[test]
    fn moving_without_resizing_updates_bounds_only() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 1., None);
        assert!(shared.take_resized());

        // Scrolling the webview around should not re-lay-out the page.
        shared.set_layout(bounds(100., 50., 640., 480.), 1., None);
        assert!(!shared.take_resized());
        assert_eq!(shared.bounds().origin, point(px(100.), px(50.)));
    }

    #[test]
    fn scale_factor_change_is_a_resize() {
        let shared = Shared::new("about:blank".into());
        shared.set_layout(bounds(0., 0., 640., 480.), 1., None);
        assert!(shared.take_resized());

        // Dragging the window to a Retina display has to reach CEF.
        shared.set_layout(bounds(0., 0., 640., 480.), 2., None);
        assert!(shared.take_resized());
        assert_eq!(shared.scale_factor(), 2.);
    }

    #[test]
    fn zero_sized_layout_is_clamped() {
        let shared = Shared::new("about:blank".into());
        // A collapsed element must not ask CEF for a zero-sized view.
        shared.set_layout(bounds(0., 0., 0., 0.), 1., None);

        assert_eq!(shared.view_size(), size(px(1.), px(1.)));
    }

    #[test]
    fn cursor_only_dirties_on_change() {
        let shared = Shared::new("about:blank".into());
        shared.take_dirty();

        shared.set_cursor(CursorStyle::PointingHand);
        assert!(shared.take_dirty());
        assert_eq!(shared.cursor(), CursorStyle::PointingHand);

        // CEF reports the cursor on every move; repeats must not force repaints.
        shared.set_cursor(CursorStyle::PointingHand);
        assert!(!shared.take_dirty());
    }

    #[test]
    fn title_and_url_track_the_page() {
        let shared = Shared::new("https://example.com/".into());
        assert_eq!(shared.url(), "https://example.com/");
        assert_eq!(shared.title(), "");

        shared.set_title("Example".into());
        shared.set_url("https://example.com/next".into());
        assert_eq!(shared.title(), "Example");
        assert_eq!(shared.url(), "https://example.com/next");
        assert!(shared.take_dirty());
    }

    #[test]
    fn load_state_round_trips() {
        let shared = Shared::new("about:blank".into());
        assert!(!shared.is_loading());
        assert!(!shared.can_go_back());

        shared.set_load_state(true, true, false);
        assert!(shared.is_loading());
        assert!(shared.can_go_back());
        assert!(!shared.can_go_forward());
        assert!(shared.take_dirty());
    }

    #[test]
    fn replacing_a_cpu_frame_hands_back_the_old_one() {
        let shared = Shared::new("about:blank".into());
        let first = cpu_frame(2, 2);
        let second = cpu_frame(2, 2);

        shared.put_frame(Frame::Cpu(first.clone()));
        // Nothing to release yet: gpui never saw a previous frame.
        assert!(shared.take_stale_cpu_frames().is_empty());

        shared.put_frame(Frame::Cpu(second));
        // The old texture has to come back so it can leave gpui's cache.
        let stale = shared.take_stale_cpu_frames();
        assert_eq!(stale.len(), 1);
        assert!(Arc::ptr_eq(&stale[0], &first));
        assert!(shared.take_stale_cpu_frames().is_empty());
    }

    #[test]
    fn the_popup_is_only_drawn_while_it_is_showing() {
        let shared = Shared::new("about:blank".into());
        shared.put_popup_frame(Frame::Cpu(cpu_frame(4, 4)));
        shared.set_popup_rect(bounds(10., 20., 100., 200.));

        // CEF paints the popup layer before it announces it, so a frame alone
        // must not put a stray dropdown on screen.
        assert!(shared.with_popup(|popup| popup.is_none()));

        shared.set_popup_visible(true);
        let rect = shared.with_popup(|popup| popup.map(|(_, rect)| rect));
        assert_eq!(rect, Some(bounds(10., 20., 100., 200.)));
    }

    #[test]
    fn hiding_the_popup_releases_its_texture() {
        let shared = Shared::new("about:blank".into());
        let frame = cpu_frame(4, 4);
        shared.put_popup_frame(Frame::Cpu(frame.clone()));
        shared.set_popup_visible(true);
        shared.take_stale_cpu_frames();

        shared.set_popup_visible(false);

        // Otherwise the dropdown would stay on screen after it closed, and its
        // texture would leak in gpui's cache.
        assert!(shared.with_popup(|popup| popup.is_none()));
        let stale = shared.take_stale_cpu_frames();
        assert_eq!(stale.len(), 1);
        assert!(Arc::ptr_eq(&stale[0], &frame));
    }

    fn cpu_frame(width: u32, height: u32) -> Arc<RenderImage> {
        let buffer = image::ImageBuffer::from_pixel(width, height, image::Rgba([0u8, 0, 0, 255]));
        Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
    }
}
