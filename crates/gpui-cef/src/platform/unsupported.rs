//! Stub for platforms other than macOS and Windows. It builds, but no webview
//! is shown.
//!
//! Linux should work on the CEF side, so pointing the `#[path]` in [`super`] at
//! the cef backend would probably be enough. That is untested, hence this stub.

use gpui::{div, App, Context, FocusHandle, IntoElement, ParentElement, Render, Styled, Window};

use crate::{RuntimeOptions, WebviewOptions};

/// Holds nothing. Present to match the other backends' API.
#[derive(Clone)]
pub struct Runtime;

impl Runtime {
    /// Does nothing.
    pub fn start(&self, _cx: &mut App) -> crate::Result<()> {
        Ok(())
    }

    /// Cookies need a browser store, which this platform does not have.
    pub fn set_cookies(&self, _cookies: &[crate::CookieSpec]) -> crate::Result<usize> {
        Err(crate::Error::Unsupported("cookies"))
    }

    /// There are no runtime events on this backend.
    pub fn on_event(&self, _listener: impl FnMut(crate::RuntimeEvent) + 'static) {}

    /// Not supported on this backend.
    pub fn control_download(&self, _id: u32, _action: crate::DownloadAction) {}

    /// Nothing is ever decided on this backend.
    pub fn forget_site_permissions(&self, _url: &str) {}

    /// Not supported on this backend.
    pub fn reserve_shortcuts(&self, _shortcuts: &[String]) {}

    /// Not supported on this backend.
    pub fn reserve_until_typing(&self, _shortcuts: &[String]) {}

    /// Never, on this backend.
    pub fn reserved_until_typing(&self) -> bool {
        false
    }

    /// Does nothing.
    pub fn shutdown(self) {}
}

/// Holds nothing. Present to match the other backends' API.
#[derive(Clone, Debug)]
pub struct EphemeralStore;

impl EphemeralStore {
    /// Always there.
    pub fn new() -> Option<Self> {
        Some(Self)
    }
}

/// Does nothing.
pub fn init(_options: RuntimeOptions) -> crate::Result<Runtime> {
    Ok(Runtime)
}

impl gpui::EventEmitter<crate::WebviewEvent> for Webview {}

/// A webview that draws nothing, with the same API as the real backends.
pub struct Webview {
    options: WebviewOptions,
    focus_handle: FocusHandle,
}

impl Webview {
    /// Creates it (and does nothing else).
    pub fn new(_window: &mut Window, cx: &mut Context<Self>, options: WebviewOptions) -> Self {
        Self {
            options,
            focus_handle: cx.focus_handle(),
        }
    }

    /// This backend has no DevTools.
    pub fn target_id(&self) -> Option<String> {
        None
    }

    /// Navigates to another URL (no-op).
    pub fn load_url(&self, _url: &str) {}
    /// Reloads the current page (no-op).
    pub fn reload(&self) {}
    /// Goes back in history (no-op).
    pub fn go_back(&self) {}
    /// Goes forward in history (no-op).
    pub fn go_forward(&self) {}
    /// Stops the current load (no-op).
    pub fn stop(&self) {}
    /// Runs JavaScript in the page (no-op).
    pub fn eval(&self, _script: &str) {}
    /// Runs JavaScript in the page as if the user had clicked (no-op).
    pub fn eval_as_user(&self, _script: &str) {}
    /// Runs JavaScript in the page and its frames (no-op).
    pub fn eval_in_all_frames(&self, _script: &str) {}
    /// The current page title. Always empty.
    pub fn title(&self) -> String {
        String::new()
    }
    /// Which engine the page is in. Always Chromium.
    pub fn engine(&self) -> crate::Engine {
        crate::Engine::Chromium
    }
    /// The current URL.
    pub fn url(&self) -> String {
        self.options.url.clone()
    }
    /// Whether a page is loading. Always false.
    pub fn is_loading(&self) -> bool {
        false
    }
    /// Whether there is history to go back to. Always false.
    pub fn can_go_back(&self) -> bool {
        false
    }
    /// Whether there is history to go forward to. Always false.
    pub fn can_go_forward(&self) -> bool {
        false
    }

    /// Device requests the page is waiting on. Not supported on this backend.
    pub fn permission_requests(&self) -> Vec<crate::PermissionRequest> {
        Vec::new()
    }

    /// Not supported on this backend.
    pub fn answer_permission(&self, _id: u64, _allow: bool) {}

    /// Not supported on this backend: nothing is ever shown.
    pub fn ask_permission(&self, _origin: &str, _wants: crate::MediaPermissions) -> u64 {
        0
    }

    /// Not supported on this backend.
    pub fn withdraw_permission(&self, _id: u64) {}

    /// Not supported on this backend: always nothing.
    pub fn media_access(&self) -> crate::MediaAccess {
        crate::MediaAccess::default()
    }

    pub fn float_video(&self) -> bool {
        false
    }

    pub fn toggle_webkit_float(&self) -> bool {
        false
    }

    pub fn can_float_video(&self) -> bool {
        false
    }

    pub fn unfloat_video(&self) -> bool {
        false
    }

    pub fn video_floats(&self) -> Option<bool> {
        None
    }

    pub fn hold_in_place(&self, _prefix: Option<String>) {}

    /// Not supported on this backend.
    pub fn set_audio_muted(&self, _muted: bool) {}

    /// Not supported on this backend.
    pub fn is_audio_muted(&self) -> bool {
        false
    }

    /// The page's icon. There is never one.
    pub fn favicon(&self) -> Option<std::sync::Arc<gpui::RenderImage>> {
        None
    }

    /// Reloads the current page, bypassing the cache (no-op).
    pub fn reload_ignoring_cache(&self) {}

    /// The page's zoom. Always its normal size.
    pub fn zoom_factor(&self) -> f64 {
        1.
    }

    /// Zooms the page (no-op).
    pub fn set_zoom_factor(&self, _factor: f64) {}

    /// Steps the page's zoom (no-op).
    pub fn zoom(&self, _zoom: crate::Zoom) {}

    /// Searches the page (no-op).
    pub fn find(&self, _text: &str, _forward: bool) {}

    /// Ends a search (no-op).
    pub fn stop_finding(&self) {}

    /// This backend has no DevTools.
    pub fn show_dev_tools(&self) {}

    /// This backend has no DevTools.
    pub fn inspect_at(&self, _x: i32, _y: i32) {}

    /// Runs an editing command (no-op).
    pub fn edit(&self, _command: crate::EditCommand) {}

    /// Shows or hides the page (no-op).
    pub fn set_hidden(&self, _hidden: bool) {}

    /// Holds the page at a size (no-op).
    pub fn hold_size(&self, _size: Option<gpui::Size<gpui::Pixels>>) {}

    /// Makes room for gpui to draw over the page (no-op).
    pub fn set_overlay(&self, _overlay: Option<(gpui::Bounds<gpui::Pixels>, gpui::Pixels, f32)>) {}

    /// Makes smaller room for gpui to draw over the page (no-op).
    pub fn set_overlay_spots(&self, _spots: Vec<(gpui::Bounds<gpui::Pixels>, gpui::Pixels)>) {}

    /// Always square.
    pub fn corner_radius(&self) -> gpui::Pixels {
        gpui::px(0.)
    }

    /// Rounds the page's corners (no-op).
    pub fn set_corner_radius(&mut self, _radius: gpui::Pixels) {}

    /// Moves the page to another window (no-op).
    pub fn move_to_window(&self, _window: &Window) {}

    /// Makes another window the page's home (no-op).
    pub fn settle_in_window(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Whether a move to another window is under way. Never.
    pub fn is_moving(&self) -> bool {
        false
    }

    /// Whether the page is a native view. It is not anything.
    pub fn is_windowed(&self) -> bool {
        false
    }

    /// Popups never open on this backend.
    pub fn adopt(
        _popup: crate::PopupId,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Self> {
        None
    }

    /// Popups never open on this backend.
    pub fn can_adopt(_popup: crate::PopupId) -> bool {
        false
    }

    /// Popups never open on this backend.
    pub fn popup_size(_popup: crate::PopupId) -> Option<(i32, i32)> {
        None
    }

    /// Popups never open on this backend.
    pub fn decline(_popup: crate::PopupId) {}

    /// Nothing ever waits on this backend.
    pub fn page_requests(&self) -> Vec<crate::PageRequest> {
        Vec::new()
    }

    /// Not supported on this backend.
    pub fn answer_page_request(&self, _id: u64, _answer: crate::PageAnswer) {}

    /// Nothing is ever offered on this backend.
    pub fn password_prompt(&self) -> Option<crate::PasswordPrompt> {
        None
    }

    /// Not supported on this backend.
    pub fn answer_password_prompt(&self, _id: i32, _answer: crate::PasswordAnswer) {}

    /// Not supported on this backend: always nothing.
    pub fn find_result(&self) -> crate::FindResult {
        crate::FindResult::default()
    }

    /// Not supported on this backend.
    pub fn close_gracefully(&self) {}

    /// Not supported on this backend.
    pub fn exit_fullscreen(&self) {}

    /// Not supported on this backend.
    pub fn print(&self) {}

    /// Not supported on this backend.
    pub fn print_to_pdf(&self, _path: &std::path::Path) {}

    /// Not supported on this backend.
    pub fn download(&self, _url: &str) {}

    /// Not supported on this backend.
    pub fn download_to(&self, _url: &str, _path: &std::path::Path) {}

    /// Nothing is ever loaded on this backend.
    pub fn page_security(&self) -> Option<crate::PageSecurity> {
        None
    }

    /// Not supported on this backend.
    pub fn view_source(&self) {}

    /// Not supported on this backend.
    pub fn replace_misspelling(&self, _word: &str) {}

    /// Not supported on this backend.
    pub fn add_to_dictionary(&self, _word: &str) {}
}

impl gpui::Focusable for Webview {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Webview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(format!(
            "webview unsupported on this platform ({})",
            self.options.url
        ))
    }
}
