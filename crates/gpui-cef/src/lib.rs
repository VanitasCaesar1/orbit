//! Embed a real browser engine as a [gpui] element.
//!
//! The backend is chosen per platform:
//!
//! | OS      | Engine                        | How it is composited |
//! |---------|-------------------------------|----------------------|
//! | macOS   | Chromium (CEF)                | Rendered off-screen and drawn as an ordinary gpui element, so it takes part in gpui's paint order: it can be clipped, rounded, and have other elements drawn on top of it. |
//! | Windows | WebView2 (wry)                | A native child window parented to the gpui window and kept in sync with the laid-out rect. Being a child HWND, it is **always in front of** everything gpui draws. |
//!
//! Why Chromium on macOS: `WKWebView` can only be attached as a child view, so it
//! never becomes part of gpui's scene — no rounded clipping, nothing on top of
//! it. CEF supports off-screen rendering, which makes the page just another
//! texture gpui can composite. WebView2 has no public off-screen API, so the
//! Windows backend uses the straightforward child-window approach.
//!
//! # Usage
//!
//! On macOS, CEF has to be brought up around gpui rather than inside it — see
//! [`init`] and [`Runtime::start`].
//!
//! ```no_run
//! fn main() {
//!     // 1. At the top of main: load CEF into the process.
//!     let runtime = gpui_cef::init(gpui_cef::RuntimeOptions::default()).unwrap();
//!
//!     // Hand the closure a *clone*. Moving the value itself in would run
//!     // cef_shutdown() the moment the closure returns.
//!     let cef = runtime.clone();
//!     gpui_platform::application().run(move |cx| {
//!         // 2. Once gpui has created NSApp, initialize CEF.
//!         cef.start(cx).unwrap();
//!         // ... cx.open_window(..., |window, cx| cx.new(|cx| Webview::new(...)))
//!     });
//!
//!     // 3. The message loop is done, so shut CEF down.
//!     runtime.shutdown();
//! }
//! ```

// The usage example above is deliberately a full `fn main`, since the ordering
// around it is the whole point.
#![allow(clippy::needless_doctest_main)]

// Only the CEF backend has a DevTools pipe to route; elsewhere it is here for
// its types and its tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod devtools_router;
mod options;
mod page;
mod panics;
mod platform;

pub use options::{CookieSpec, Engine, RuntimeOptions, SameSite, WebviewOptions};
pub use page::{
    is_at_host, is_browser_url, quarantine_value, unique_download_path, without_bidi_controls,
    ClientCertificate, ContextMenuBuilder, ContextTarget, CrashKind, DialogKind, Disposition,
    DownloadAction, DownloadState, DownloadUpdate, FindResult, MediaKind, MenuEntry, NativeCommand,
    PageAnswer, PageRequest, PageSecurity, PasswordAnswer, PasswordPrompt, PopupId, RuntimeEvent,
    SiteCertificate, MAX_MENU_COMMAND,
};
pub use panics::guard;
pub use platform::{
    engine_version, floats_videos, init, profile_ready, saves_passwords, EphemeralStore, Runtime,
    Webview,
};

/// Controls Chromium's extension system. Needs
/// [`RuntimeOptions::extensions_enabled`]. Every function here blocks until
/// Chromium answers, so call them off the main thread, which Chromium runs on.
pub mod extensions {
    pub use crate::platform::devtools::{capture_page, load, loaded, unload};
}

/// A page's DevTools, for reading and driving it from code over the private
/// pipe (see [`RuntimeOptions::extensions_enabled`]). A [`devtools::Session`]
/// is attached to one page by its [`Webview::target_id`]; every call blocks
/// until Chromium answers, so keep them off the main thread.
pub mod devtools {
    pub use crate::devtools_router::Event;
    pub use crate::platform::devtools::Session;
}

/// A step of page zoom, as Chrome's Cmd-+, Cmd-- and Cmd-0 take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zoom {
    In,
    Out,
    Reset,
}

/// An editing command run on the page's focused frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditCommand {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// Devices a page can ask for. On a [`PermissionRequest`], what it wants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaPermissions {
    pub camera: bool,
    pub microphone: bool,
    /// A screen or window. CEF has no picker of its own: granting this shares
    /// the source the page named through `getUserMedia`, and the main display
    /// when it named none, as `getDisplayMedia` cannot. The application is
    /// never told which.
    pub screen: bool,
    /// The device's location.
    pub location: bool,
    /// Showing notifications.
    pub notifications: bool,
    /// Reading the clipboard.
    pub clipboard: bool,
    /// Something else, in words, as CEF's prompt asked for it: MIDI, local
    /// fonts, window placement and so on.
    pub other: Option<&'static str>,
}

/// A page waiting for the user to allow or block devices. Answer it with
/// [`Webview::answer_permission`]; until then the page's request stays open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: u64,
    /// The asking origin, like `https://meet.google.com/`.
    pub origin: String,
    pub wants: MediaPermissions,
}

/// Which devices a page is capturing right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaAccess {
    pub camera: bool,
    pub microphone: bool,
}

impl MediaAccess {
    /// Capturing anything: most likely a call.
    pub fn any(&self) -> bool {
        self.camera || self.microphone
    }
}

/// What a [`Webview`] reports to the application, through
/// [`gpui::EventEmitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebviewEvent {
    /// A message the page posted with the script [`post_message_script`]
    /// returns.
    ///
    /// Untrusted: any script running in the page can post one, so treat it as
    /// input from the page, not from the application.
    Message(String),
    /// The page wants this address opened somewhere else, and has no need of
    /// the result: a Cmd-click, or a link that gave up its opener.
    OpenUrl {
        url: String,
        disposition: Disposition,
    },
    /// The page opened a window. Take it with `Webview::adopt`.
    PopupOpened {
        popup: PopupId,
        url: String,
        disposition: Disposition,
    },
    /// The page tried to open a window with nobody having clicked anything.
    /// It got nothing; the application may want to say so.
    PopupBlocked(String),
    /// The page wants an address no browser can show, one for another app:
    /// `mailto:`, `zoommtg:` and so on. The navigation was stopped, and what
    /// to do about it is the application's to decide.
    ///
    /// Untrusted: any page can ask this of any address.
    ExternalUrl {
        url: String,
        /// The address of the frame that asked, for telling whose request
        /// this is: the frame that opened the window, or the frame that is
        /// navigating. An `about:blank` or `about:srcdoc` frame, which has its
        /// creator's origin, is reported as the frame above it. Empty when
        /// CEF did not say.
        frame_url: String,
        /// Someone clicked something, rather than a script acting alone.
        user_gesture: bool,
        /// The page itself asked, rather than a frame inside it.
        main_frame: bool,
    },
    /// The page's process died. The page stays on screen, frozen, until it is
    /// reloaded.
    Crashed(CrashKind),
    /// The page went fullscreen, or came back. Take the whole window for it.
    Fullscreen(bool),
    /// A row of the right-click menu was chosen.
    ContextCommand { command: u32, target: ContextTarget },
    /// The page is asking to be closed: `window.close()`.
    CloseRequested,
    /// A link was hovered, or left. Empty when there is none.
    StatusText(String),
    /// `Webview::print_to_pdf` has finished with this file.
    PdfSaved { path: std::path::PathBuf, ok: bool },
}

/// What a console line starts with when it is a message for the application.
/// The page never needs to spell it out: [`post_message_script`] does.
pub const MESSAGE_PREFIX: &str = "gpui-cef:message:";

/// What a page's script posts, after [`MESSAGE_PREFIX`], when the page has
/// first painted. It is not passed on as a message: a new windowed page is
/// kept out of sight until it has something of its own to show, and this is
/// what shows it.
pub const FIRST_PAINT: &str = "first-paint";

/// JavaScript that evaluates `expression`, turns it into a string, and posts
/// it to the application as a [`WebviewEvent::Message`]. Pass it to
/// [`Webview::eval`], or embed it in a script that does.
///
/// Messages travel through the page's console, which both backends can
/// observe without code in the page's own process.
pub fn post_message_script(expression: &str) -> String {
    format!("console.debug({MESSAGE_PREFIX:?} + String({expression}))")
}

/// The message a console line carries, if it is one.
pub fn message_payload(line: &str) -> Option<&str> {
    line.strip_prefix(MESSAGE_PREFIX)
}

/// The message a console line carries, if it is one and the script that wrote
/// it, `source`, is the one [`WebviewOptions::message_source`] names. A page can
/// name any script in a `//# sourceURL` comment, so the page showing, `page_url`,
/// has to be from that script's folder too: that is set by the engine at commit.
pub fn trusted_payload<'a>(
    line: &'a str,
    source: &str,
    page_url: &str,
    required: Option<&str>,
) -> Option<&'a str> {
    message_payload(line).filter(|_| {
        required.is_none_or(|required| {
            let folder = required.rfind('/').map(|slash| &required[..=slash]);
            source == required && folder.is_some_and(|folder| page_url.starts_with(folder))
        })
    })
}

/// Something went wrong bringing up the browser engine.
#[derive(Debug)]
pub enum Error {
    /// The Chromium Embedded Framework could not be loaded. On macOS the
    /// executable has to live inside a bundled `.app`.
    LibraryLoad(String),
    /// `cef_initialize` failed.
    Initialize,
    /// Another copy is already running with this profile, and has been
    /// handed what this one was launched with. Nothing went wrong: this copy
    /// is only meant to leave.
    AlreadyRunning,
    /// The backend cannot do this on this platform.
    Unsupported(&'static str),
    /// The webview backend could not be created.
    Backend(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::LibraryLoad(path) => write!(
                f,
                "failed to load the Chromium Embedded Framework (looked next to {path}). \
                 the executable must live inside a bundled .app — see `just bundle`"
            ),
            Error::Initialize => write!(f, "cef_initialize() failed"),
            Error::AlreadyRunning => write!(f, "another copy is already running"),
            Error::Unsupported(what) => write!(f, "not supported on this platform: {what}"),
            Error::Backend(msg) => write!(f, "failed to create the webview backend: {msg}"),
        }
    }
}

impl std::error::Error for Error {}

/// The result type used throughout this crate.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_posted_message_reads_back_from_its_console_line() {
        let script = post_message_script("document.title");
        assert_eq!(
            script,
            r#"console.debug("gpui-cef:message:" + String(document.title))"#
        );
        assert_eq!(
            message_payload(r#"gpui-cef:message:{"a":1}"#),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(message_payload("an ordinary log line"), None);
    }

    #[test]
    fn a_page_cannot_speak_for_the_script_a_webview_trusts() {
        let host = "chrome-extension://abc/orbit_bridge/host.js";
        let page = "chrome-extension://abc/orbit_bridge/host.html";
        let line = r#"gpui-cef:message:{"a":1}"#;
        assert_eq!(
            trusted_payload(line, host, page, Some(host)),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(
            trusted_payload(line, "https://evil.example/x.js", page, Some(host)),
            None
        );
        assert_eq!(trusted_payload(line, "", page, Some(host)), None);
        assert_eq!(
            trusted_payload(line, &format!("{host}.evil.example"), page, Some(host)),
            None
        );
        assert_eq!(
            trusted_payload(line, "https://a.example/x.js", page, None),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(trusted_payload("a log line", host, page, Some(host)), None);
    }

    #[test]
    fn a_page_sent_elsewhere_cannot_borrow_the_trusted_scripts_name() {
        let host = "chrome-extension://abc/orbit_bridge/host.js";
        let line = r#"gpui-cef:message:{"a":1}"#;
        assert_eq!(
            trusted_payload(line, host, "https://evil.example/", Some(host)),
            None
        );
    }
}
