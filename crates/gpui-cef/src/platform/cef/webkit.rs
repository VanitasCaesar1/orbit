//! A page in WebKit, the engine macOS has of its own, in place of Chromium.
//!
//! This is for what Chromium cannot play here: video under DRM. Netflix and
//! the like want Widevine with a browser Google has signed, which takes a
//! licence from Google. WebKit plays them with FairPlay, which every Mac has.
//! So such a page is a `WKWebView`, in the same clip view a Chromium page's
//! view sits in (`native::NativeView`), laid out and rounded and hidden by
//! the same code. It is WebKit through and through, and says so: nothing of
//! Chromium is dressed up as Safari, which the services' terms and Apple's
//! licensing of FairPlay do not allow.
//!
//! It is a plainer page than a Chromium one. It has its own sign-ins, in
//! WebKit's store for this application, and no extensions.

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{c_void, CStr, CString},
    rc::{Rc, Weak},
};

use objc2::{
    msg_send,
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
    sel,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use super::shared::Shared;

#[link(name = "WebKit", kind = "framework")]
extern "C" {}

/// What WebKit puts after its own name in the user agent, so that it reads
/// as Safari's does. WebKit leaves it out for an application's own views, and
/// sites that look for it then take the page for something lesser.
const AS_SAFARI: &CStr = c"Version/18.6 Safari/605.1.15";

thread_local! {
    /// The page each of our views and delegates belongs to, by address: the
    /// way back from a message AppKit or WebKit sends them.
    static PAGES: RefCell<HashMap<usize, Weak<Shared>>> = RefCell::default();
}

fn page_of(object: &AnyObject) -> Option<Rc<Shared>> {
    let key = object as *const AnyObject as usize;
    PAGES.with_borrow(|pages| pages.get(&key).and_then(Weak::upgrade))
}

/// An `NSString` of `text`, autoreleased.
fn ns_string(text: &str) -> Option<*mut AnyObject> {
    let text = CString::new(text).ok()?;
    // SAFETY: a plain class message with a C string that outlives the call.
    let string: *mut AnyObject =
        unsafe { msg_send![AnyClass::get(c"NSString")?, stringWithUTF8String: text.as_ptr()] };
    (!string.is_null()).then_some(string)
}

/// What an `NSString` says. Empty for none.
///
/// # Safety
/// `string` is null or a live `NSString`.
unsafe fn text_of(string: *mut AnyObject) -> String {
    let Some(string) = string.as_ref() else {
        return String::new();
    };
    let bytes: *const std::ffi::c_char = msg_send![string, UTF8String];
    if bytes.is_null() {
        return String::new();
    }
    CStr::from_ptr(bytes).to_string_lossy().into_owned()
}

/// The keystroke a key event is, as gpui names them, if it is one an
/// application could have bound: with Command or Control held.
///
/// # Safety
/// `event` is a live key `NSEvent`.
unsafe fn keystroke_of(event: &AnyObject) -> Option<gpui::Keystroke> {
    const SHIFT: usize = 1 << 17;
    const CONTROL: usize = 1 << 18;
    const OPTION: usize = 1 << 19;
    const COMMAND: usize = 1 << 20;
    let flags: usize = msg_send![event, modifierFlags];
    if flags & (COMMAND | CONTROL) == 0 {
        return None;
    }
    // The key as it is with nothing held: Shift would make it a capital, or
    // the sign above a digit, and Option something else again.
    let plain: *mut AnyObject = msg_send![event, charactersByApplyingModifiers: 0_usize];
    let plain = text_of(plain);
    let mut chars = plain.chars();
    let (Some(first), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let key = match first {
        '\r' | '\u{3}' => "enter".to_string(),
        '\t' => "tab".to_string(),
        ' ' => "space".to_string(),
        '\u{1b}' => "escape".to_string(),
        '\u{7f}' | '\u{8}' => "backspace".to_string(),
        '\u{f700}' => "up".to_string(),
        '\u{f701}' => "down".to_string(),
        '\u{f702}' => "left".to_string(),
        '\u{f703}' => "right".to_string(),
        '\u{f728}' => "delete".to_string(),
        '\u{f729}' => "home".to_string(),
        '\u{f72b}' => "end".to_string(),
        '\u{f72c}' => "pageup".to_string(),
        '\u{f72d}' => "pagedown".to_string(),
        other if other.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&other) => return None,
        other => other.to_lowercase().collect(),
    };
    Some(gpui::Keystroke {
        modifiers: gpui::Modifiers {
            control: flags & CONTROL != 0,
            alt: flags & OPTION != 0,
            shift: flags & SHIFT != 0,
            platform: flags & COMMAND != 0,
            function: false,
        },
        key,
        key_char: None,
    })
}

/// Our view's `performKeyEquivalent:`. The application's own shortcuts are
/// taken here, before WebKit or the page can have them, and handed to gpui
/// by the pump, as a Chromium page's are. Everything else is WebKit's.
extern "C-unwind" fn key_equivalent(this: &AnyObject, _: Sel, event: *mut AnyObject) -> Bool {
    // SAFETY: AppKit calls this with a live key event. The message to super
    // is the one being overridden, with the same argument.
    unsafe {
        if let (Some(event), Some(page)) = (event.as_ref(), page_of(this)) {
            if let Some(keystroke) = keystroke_of(event) {
                if page.is_reserved_shortcut(&keystroke) {
                    page.push_shortcut(keystroke);
                    return Bool::YES;
                }
            }
        }
        match AnyClass::get(c"WKWebView") {
            Some(webkit) => msg_send![super(this, webkit), performKeyEquivalent: event],
            None => Bool::NO,
        }
    }
}

/// Our view's `becomeFirstResponder`: a click in the page gives it the
/// keyboard, and gpui has to hear of it, or its focus stays where it was and
/// the next shortcut goes to the wrong thing.
extern "C-unwind" fn become_first_responder(this: &AnyObject, _: Sel) -> Bool {
    if let Some(page) = page_of(this) {
        page.set_page_got_focus();
    }
    // SAFETY: the message being overridden, passed on.
    unsafe {
        match AnyClass::get(c"WKWebView") {
            Some(webkit) => msg_send![super(this, webkit), becomeFirstResponder],
            None => Bool::NO,
        }
    }
}

/// `WKWebView`, with the two overrides above.
fn view_class() -> Option<&'static AnyClass> {
    static CLASS: std::sync::OnceLock<Option<&'static AnyClass>> = std::sync::OnceLock::new();
    *CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new(c"OrbitWebKitView", AnyClass::get(c"WKWebView")?)?;
        // SAFETY: the signatures match what AppKit calls these with.
        unsafe {
            builder.add_method(
                sel!(performKeyEquivalent:),
                key_equivalent as extern "C-unwind" fn(_, _, _) -> _,
            );
            builder.add_method(
                sel!(becomeFirstResponder),
                become_first_responder as extern "C-unwind" fn(_, _) -> _,
            );
        }
        Some(builder.register())
    })
}

/// The UI delegate's `webView:createWebViewWithConfiguration:
/// forNavigationAction:windowFeatures:`. The page wants a window: a link
/// with `target=_blank`, or `window.open`. It gets none of WebKit's, which
/// would have nowhere to show. The address goes to the application, to open
/// as a tab in whichever engine suits it.
extern "C-unwind" fn create_web_view(
    this: &AnyObject,
    _: Sel,
    _view: *mut AnyObject,
    _configuration: *mut AnyObject,
    action: *mut AnyObject,
    _features: *mut AnyObject,
) -> *mut AnyObject {
    // SAFETY: WebKit calls this with a live navigation action.
    unsafe {
        if let (Some(action), Some(page)) = (action.as_ref(), page_of(this)) {
            let request: *mut AnyObject = msg_send![action, request];
            if let Some(request) = request.as_ref() {
                let url: *mut AnyObject = msg_send![request, URL];
                if let Some(url) = url.as_ref() {
                    let url = text_of(msg_send![url, absoluteString]);
                    if !url.is_empty() {
                        page.push_event(crate::WebviewEvent::OpenUrl {
                            url,
                            disposition: crate::Disposition::ForegroundTab,
                        });
                        page.mark_dirty();
                    }
                }
            }
        }
    }
    std::ptr::null_mut()
}

/// The delegate's `userContentController:didReceiveScriptMessage:`: our
/// scripts in the page list its icons (see [`super::webkit_icon`]) and say
/// whether a video of it floats ([`FLOAT_SCRIPT`]). They post from a world
/// of their own, which the page cannot reach, but what they say is read with
/// care all the same.
extern "C-unwind" fn script_message(
    this: &AnyObject,
    _: Sel,
    _controller: *mut AnyObject,
    message: *mut AnyObject,
) {
    // SAFETY: WebKit calls this with a live script message on the main
    // thread. Every object read from it is checked for its class first.
    unsafe {
        let (Some(message), Some(page)) = (message.as_ref(), page_of(this)) else {
            return;
        };
        let name = text_of(msg_send![message, name]);
        let frame: *mut AnyObject = msg_send![message, frameInfo];
        let main: Bool = match frame.as_ref() {
            Some(frame) => msg_send![frame, isMainFrame],
            None => Bool::NO,
        };
        if name.as_bytes() == FLOAT_HANDLER.to_bytes() {
            // A yes or a no, whether a video of the page floats; or a few
            // words on why one asked to did not.
            let (Some(number), Some(string)) =
                (AnyClass::get(c"NSNumber"), AnyClass::get(c"NSString"))
            else {
                return;
            };
            let body: *mut AnyObject = msg_send![message, body];
            let Some(body) = body.as_ref() else {
                return;
            };
            if !main.as_bool() {
                return;
            }
            let is_number: Bool = msg_send![body, isKindOfClass: number];
            let is_string: Bool = msg_send![body, isKindOfClass: string];
            if is_number.as_bool() {
                let floating: Bool = msg_send![body, boolValue];
                page.set_webkit_floating(floating.as_bool());
            } else if is_string.as_bool() {
                let reason = text_of(body as *const AnyObject as *mut AnyObject);
                let reason = float_reason(&reason);
                let url = page.url();
                let host = url.split_once("://").map_or("", |(_, rest)| {
                    rest.split(['/', '?', '#']).next().unwrap_or("")
                });
                log::info!("webkit float refused on {host}: {reason}");
            }
            return;
        }
        if name.as_bytes() != super::webkit_icon::HANDLER.to_bytes() {
            return;
        }
        let (Some(array), Some(string)) = (AnyClass::get(c"NSArray"), AnyClass::get(c"NSString"))
        else {
            return;
        };
        let body: *mut AnyObject = msg_send![message, body];
        let Some(body) = body.as_ref() else {
            return;
        };
        let is_array: Bool = msg_send![body, isKindOfClass: array];
        if !main.as_bool() || !is_array.as_bool() {
            return;
        }
        let count: usize = msg_send![body, count];
        let mut urls = Vec::new();
        for index in 0..count.min(16) {
            let item: *mut AnyObject = msg_send![body, objectAtIndex: index];
            let Some(item) = item.as_ref() else {
                continue;
            };
            let is_string: Bool = msg_send![item, isKindOfClass: string];
            if is_string.as_bool() {
                urls.push(text_of(item as *const AnyObject as *mut AnyObject));
            }
        }
        super::webkit_icon::listed(&page, urls);
    }
}

fn delegate_class() -> Option<&'static AnyClass> {
    static CLASS: std::sync::OnceLock<Option<&'static AnyClass>> = std::sync::OnceLock::new();
    *CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new(c"OrbitWebKitDelegate", AnyClass::get(c"NSObject")?)?;
        // SAFETY: the signature matches `WKUIDelegate`'s.
        unsafe {
            builder.add_method(
                sel!(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:),
                create_web_view as extern "C-unwind" fn(_, _, _, _, _, _) -> _,
            );
            builder.add_method(
                sel!(userContentController:didReceiveScriptMessage:),
                script_message as extern "C-unwind" fn(_, _, _, _),
            );
        }
        if let Some(protocol) = objc2::runtime::AnyProtocol::get(c"WKScriptMessageHandler") {
            builder.add_protocol(protocol);
        }
        Some(builder.register())
    })
}

/// The world our scripts run in: WebKit's for an application's own scripts,
/// apart from the page's (macOS 11 and later).
fn our_world() -> Option<&'static AnyObject> {
    // SAFETY: a class message with no arguments; the world lives as long as
    // the process.
    unsafe {
        let world: *mut AnyObject =
            msg_send![AnyClass::get(c"WKContentWorld")?, defaultClientWorld];
        world.as_ref()
    }
}

/// The name the float script posts to, in its own world.
const FLOAT_HANDLER: &CStr = c"orbitFloat";
/// The most of a reason a float did not happen that is kept.
const MAX_FLOAT_REASON: usize = 200;

/// A reason the float scripts gave, kept short and on one line: it is the
/// page's doing in part (an error's message), so it is not trusted.
fn float_reason(reason: &str) -> String {
    reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_FLOAT_REASON)
        .collect()
}

/// Says whether a video of the page floats, at the start and whenever that
/// changes. It runs in our own world, where the page can neither post to the
/// handler nor change what `document` and the videos answer, and it reports
/// what it sees rather than what any event claims.
const FLOAT_SCRIPT: &CStr = cr#"(() => {
  let last = null;
  const post = () => {
    const floating = !!document.pictureInPictureElement ||
      [...document.querySelectorAll('video')]
        .some(video => video.webkitPresentationMode === 'picture-in-picture');
    if (floating === last) return;
    last = floating;
    window.webkit.messageHandlers.orbitFloat.postMessage(floating);
  };
  for (const type of ['enterpictureinpicture', 'leavepictureinpicture',
                      'webkitpresentationmodechanged']) {
    document.addEventListener(type, () => setTimeout(post, 0), true);
  }
  // Back from the back/forward cache: say it again, whatever was said last.
  addEventListener('pageshow', event => {
    if (event.persisted) last = null;
    post();
  });
  post();
})()"#;

/// The scripts of ours each page gets, with the handler each posts to and
/// when it starts.
const AT_DOCUMENT_START: isize = 0;
const AT_DOCUMENT_END: isize = 1;
fn our_scripts() -> [(&'static CStr, &'static CStr, isize); 2] {
    [
        (
            super::webkit_icon::HANDLER,
            super::webkit_icon::SCRIPT,
            AT_DOCUMENT_END,
        ),
        (FLOAT_HANDLER, FLOAT_SCRIPT, AT_DOCUMENT_START),
    ]
}

/// Puts our scripts into `configuration`, each posting to `delegate` from a
/// world the page cannot reach.
///
/// # Safety
/// `configuration` is a live `WKWebViewConfiguration`, and `delegate` a live
/// instance of [`delegate_class`].
unsafe fn listen(configuration: &AnyObject, delegate: *mut AnyObject) {
    let (Some(world), Some(delegate)) = (our_world(), delegate.as_ref()) else {
        return;
    };
    let controller: *mut AnyObject = msg_send![configuration, userContentController];
    let (Some(controller), Some(class)) = (controller.as_ref(), AnyClass::get(c"WKUserScript"))
    else {
        return;
    };
    for (handler, source, when) in our_scripts() {
        let Some(name) = ns_string(&String::from_utf8_lossy(handler.to_bytes())) else {
            continue;
        };
        let source: *mut AnyObject = msg_send![
            AnyClass::get(c"NSString").expect("Foundation is linked"),
            stringWithUTF8String: source.as_ptr()
        ];
        let script: *mut AnyObject = msg_send![class, alloc];
        let script: *mut AnyObject = msg_send![
            script,
            initWithSource: source,
            injectionTime: when,
            forMainFrameOnly: Bool::YES,
            inContentWorld: world
        ];
        let Some(script) = script.as_ref() else {
            continue;
        };
        let _: () = msg_send![controller, addUserScript: script];
        let _: () = msg_send![script, release];
        let _: () = msg_send![
            controller,
            addScriptMessageHandler: delegate,
            contentWorld: world,
            name: name
        ];
    }
}

/// What a page is showing and can do, as WebKit has it now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct State {
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// A `WKWebView` of ours and its delegate. One reference to each is held
/// here, and given up in [`Self::dispose`].
#[derive(Clone, Copy)]
pub(crate) struct WebKitPage {
    view: *mut AnyObject,
    delegate: *mut AnyObject,
}

impl WebKitPage {
    /// Makes the view, `size` in points, in `parent` (gpui's view), and
    /// starts it on `url`. `None` where there is no WebKit to be had.
    pub(crate) fn create(
        parent: *mut c_void,
        size: (f64, f64),
        url: &str,
        page: &Rc<Shared>,
    ) -> Option<Self> {
        let parent: *mut AnyObject = parent.cast();
        // SAFETY: WebKit's documented way to make a web view, on the main
        // thread, into gpui's live content view.
        unsafe {
            let parent = parent.as_ref()?;
            let configuration: *mut AnyObject =
                msg_send![AnyClass::get(c"WKWebViewConfiguration")?, new];
            let configuration_ref = configuration.as_ref()?;
            let as_safari: *mut AnyObject = msg_send![
                AnyClass::get(c"NSString")?,
                stringWithUTF8String: AS_SAFARI.as_ptr()
            ];
            let _: () = msg_send![configuration_ref, setApplicationNameForUserAgent: as_safari];
            // A video's own fullscreen button, which is off unless asked for
            // (macOS 12.3 and later).
            let preferences: *mut AnyObject = msg_send![configuration_ref, preferences];
            if let Some(preferences) = preferences.as_ref() {
                let can: Bool =
                    msg_send![preferences, respondsToSelector: sel!(setElementFullscreenEnabled:)];
                if can.as_bool() {
                    let _: () = msg_send![preferences, setElementFullscreenEnabled: Bool::YES];
                }
                // Picture in Picture, which WebKit leaves off in apps on the
                // Mac: without it no video can float, and a page is told the
                // mode is not supported. This one is WebKit's private setting
                // (Safari's is on), so only where it is to be had.
                let can: Bool = msg_send![
                    preferences,
                    respondsToSelector: sel!(_setAllowsPictureInPictureMediaPlayback:)
                ];
                if can.as_bool() {
                    let _: () =
                        msg_send![preferences, _setAllowsPictureInPictureMediaPlayback: Bool::YES];
                }
            }
            let delegate: *mut AnyObject = msg_send![delegate_class()?, new];
            listen(configuration_ref, delegate);
            let frame = NSRect::new(NSPoint::new(0., 0.), NSSize::new(size.0, size.1));
            let view: *mut AnyObject = msg_send![view_class()?, alloc];
            let view: *mut AnyObject =
                msg_send![view, initWithFrame: frame, configuration: configuration_ref];
            let _: () = msg_send![configuration, release];
            let view_ref = view.as_ref()?;
            let _: () = msg_send![view_ref, setAllowsBackForwardNavigationGestures: Bool::YES];
            let _: () = msg_send![view_ref, setAllowsMagnification: Bool::YES];
            let _: () = msg_send![view_ref, setUIDelegate: delegate];
            PAGES.with_borrow_mut(|pages| {
                pages.insert(view as usize, Rc::downgrade(page));
                pages.insert(delegate as usize, Rc::downgrade(page));
            });
            let _: () = msg_send![parent, addSubview: view_ref];
            let made = Self { view, delegate };
            made.load_url(url);
            Some(made)
        }
    }

    /// The view, for [`super::native::NativeView::wrap`].
    pub(crate) fn view_ptr(&self) -> *mut c_void {
        self.view.cast()
    }

    fn view(&self) -> &AnyObject {
        // SAFETY: ours until `dispose`, which consumes the only copy that
        // is used afterwards.
        unsafe { &*self.view }
    }

    pub(crate) fn load_url(&self, url: &str) {
        let Some(text) = ns_string(url) else {
            return;
        };
        // SAFETY: plain Foundation and WebKit messages on live objects.
        unsafe {
            let (Some(url_class), Some(request_class)) =
                (AnyClass::get(c"NSURL"), AnyClass::get(c"NSURLRequest"))
            else {
                return;
            };
            let url: *mut AnyObject = msg_send![url_class, URLWithString: text];
            if url.is_null() {
                log::warn!("WebKit was given an address it cannot read");
                return;
            }
            let request: *mut AnyObject = msg_send![request_class, requestWithURL: url];
            let _: *mut AnyObject = msg_send![self.view(), loadRequest: request];
        }
    }

    pub(crate) fn reload(&self, ignoring_cache: bool) {
        // SAFETY: as above.
        unsafe {
            let _: *mut AnyObject = if ignoring_cache {
                msg_send![self.view(), reloadFromOrigin]
            } else {
                msg_send![self.view(), reload]
            };
        }
    }

    pub(crate) fn stop(&self) {
        // SAFETY: as above.
        unsafe {
            let _: () = msg_send![self.view(), stopLoading];
        }
    }

    pub(crate) fn go_back(&self) {
        // SAFETY: as above.
        unsafe {
            let _: *mut AnyObject = msg_send![self.view(), goBack];
        }
    }

    pub(crate) fn go_forward(&self) {
        // SAFETY: as above.
        unsafe {
            let _: *mut AnyObject = msg_send![self.view(), goForward];
        }
    }

    /// Runs a script in the page, with nothing made of what comes of it.
    pub(crate) fn eval(&self, script: &str) {
        let Some(script) = ns_string(script) else {
            return;
        };
        // SAFETY: as above. The completion handler is a block, and none is
        // allowed. `msg_send!` has no way to say "no block" without the
        // block's type, so this one message goes by `objc_msgSend` itself,
        // with the signature WebKit declares for it.
        unsafe {
            let send: unsafe extern "C-unwind" fn() = objc2::ffi::objc_msgSend;
            let send: unsafe extern "C-unwind" fn(
                *mut AnyObject,
                Sel,
                *mut AnyObject,
                *mut c_void,
            ) = std::mem::transmute(send);
            send(
                self.view,
                sel!(evaluateJavaScript:completionHandler:),
                script,
                std::ptr::null_mut(),
            );
        }
    }

    /// Runs a script in our own world, as the user's gesture: the page's
    /// scripts cannot see it or change what it calls (a page can replace
    /// `requestPictureInPicture` for its own world only). Where WebKit has no
    /// worlds (before macOS 11), in the page's.
    pub(crate) fn eval_in_our_world(&self, script: &str) {
        let Some(world) = our_world() else {
            return self.eval(script);
        };
        let selector = sel!(evaluateJavaScript:inFrame:inContentWorld:completionHandler:);
        // SAFETY: as above.
        let responds: Bool = unsafe { msg_send![self.view(), respondsToSelector: selector] };
        if !responds.as_bool() {
            return self.eval(script);
        }
        let Some(script) = ns_string(script) else {
            return;
        };
        // SAFETY: as in `eval`, with the signature WebKit declares: no frame
        // is the main frame, and no completion handler is allowed.
        unsafe {
            let send: unsafe extern "C-unwind" fn() = objc2::ffi::objc_msgSend;
            let send: unsafe extern "C-unwind" fn(
                *mut AnyObject,
                Sel,
                *mut AnyObject,
                *mut AnyObject,
                *const AnyObject,
                *mut c_void,
            ) = std::mem::transmute(send);
            send(
                self.view,
                selector,
                script,
                std::ptr::null_mut(),
                world,
                std::ptr::null_mut(),
            );
        }
    }

    pub(crate) fn set_magnification(&self, factor: f64) {
        // SAFETY: as above.
        unsafe {
            let _: () = msg_send![self.view(), setPageZoom: factor];
        }
    }

    pub(crate) fn magnification(&self) -> f64 {
        // SAFETY: as above.
        unsafe { msg_send![self.view(), pageZoom] }
    }

    pub(crate) fn state(&self) -> State {
        // SAFETY: as above.
        unsafe {
            let url: *mut AnyObject = msg_send![self.view(), URL];
            let url = match url.as_ref() {
                Some(url) => text_of(msg_send![url, absoluteString]),
                None => String::new(),
            };
            let loading: Bool = msg_send![self.view(), isLoading];
            let back: Bool = msg_send![self.view(), canGoBack];
            let forward: Bool = msg_send![self.view(), canGoForward];
            State {
                title: text_of(msg_send![self.view(), title]),
                url,
                loading: loading.as_bool(),
                can_go_back: back.as_bool(),
                can_go_forward: forward.as_bool(),
            }
        }
    }

    /// Stops the page and lets the view and its delegate go. The view has
    /// been taken out of the window by then (`NativeView::dispose`).
    pub(crate) fn dispose(self) {
        let page = PAGES.with_borrow_mut(|pages| {
            pages.remove(&(self.view as usize));
            pages.remove(&(self.delegate as usize))
        });
        if let Some(page) = page.and_then(|page| page.upgrade()) {
            super::webkit_icon::forget(&page);
        }
        // SAFETY: the last use of both; `create` owns a reference to each.
        unsafe {
            let _: () = msg_send![self.view(), stopLoading];
            // The page's scripts hold on to the delegate: let it go.
            let configuration: *mut AnyObject = msg_send![self.view(), configuration];
            if let (Some(configuration), Some(world)) = (configuration.as_ref(), our_world()) {
                let controller: *mut AnyObject = msg_send![configuration, userContentController];
                if let Some(controller) = controller.as_ref() {
                    for (handler, _, _) in our_scripts() {
                        let Some(name) = ns_string(&String::from_utf8_lossy(handler.to_bytes()))
                        else {
                            continue;
                        };
                        let _: () = msg_send![
                            controller,
                            removeScriptMessageHandlerForName: name,
                            contentWorld: world
                        ];
                    }
                }
            }
            let _: () = msg_send![self.view(), setUIDelegate: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![self.view, release];
            let _: () = msg_send![self.delegate, release];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_kept_short_and_on_one_line() {
        assert_eq!(
            float_reason("NotAllowedError: no\ngesture"),
            "NotAllowedError: no gesture"
        );
        assert_eq!(
            float_reason(&"x".repeat(1000)).chars().count(),
            MAX_FLOAT_REASON
        );
    }

    #[test]
    fn the_float_scripts_say_why_and_run_as_one() {
        for script in [
            super::super::float::WEBKIT_FLOAT,
            super::super::float::WEBKIT_TOGGLE,
        ] {
            assert!(script.starts_with("(() => {") && script.ends_with("})()"));
            assert!(script.contains("removeAttribute('disablepictureinpicture')"));
            assert!(script.contains("why("));
        }
    }
}
