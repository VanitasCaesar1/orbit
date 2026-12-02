//! macOS backend: render Chromium (CEF) off-screen and composite it into gpui.
//!
//! # How it fits together
//!
//! 1. CEF is brought up in two steps, [`init`] then [`Runtime::start`], to avoid
//!    fighting gpui over `NSApp`. See [`Runtime`] for why.
//! 2. [`Webview::new`] creates a windowless browser. CEF then reports every
//!    repaint through the handlers in [`handlers`].
//! 3. Frames arrive either as a CPU-side BGRA buffer (`OnPaint`, the default) or
//!    as a shared IOSurface (`OnAcceleratedPaint`, opt-in). Both land in
//!    [`shared::Shared`], and [`WebviewSurface`] draws whichever is current.
//! 4. CEF's message loop is driven by a `CFRunLoopTimer` installed on the main
//!    run loop; see [`pump`] for why it cannot live on gpui's executor.

mod copy;
pub mod devtools_pipe;
pub(crate) mod float;
mod handlers;
mod ime;
mod input;
mod media;
mod native;
mod nsapp;
mod page;
pub mod passwords;
mod pump;
mod shared;
mod swipe;
mod webkit;
mod webkit_icon;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// Whether `GPUI_CEF_*` development switches are honoured, from
/// [`RuntimeOptions::dev_switches`]. Read before the runtime is up too, so it
/// lives here rather than in the runtime.
static DEV_SWITCHES: AtomicBool = AtomicBool::new(false);

pub(crate) fn dev_switch(name: &str) -> bool {
    DEV_SWITCHES.load(Ordering::Relaxed) && std::env::var_os(name).is_some()
}

pub(crate) fn input_trace(message: impl std::fmt::Display) {
    // Every key pressed, passwords included: never in a build that refuses
    // development switches.
    if dev_switch("GPUI_CEF_INPUT_TRACE") {
        eprintln!("[gpui-cef-input] {message}");
    }
}

use cef::{
    browser_host_create_browser_sync, execute_process, initialize, library_loader::LibraryLoader,
    rc::Rc as _, request_context_create_context, wrap_request_context_handler, Browser,
    BrowserHost, BrowserSettings, CefString, ImplBrowser, ImplBrowserHost, ImplFrame,
    ImplRequestContext, ImplRequestContextHandler, RequestContext, RequestContextHandler,
    RequestContextSettings, Settings, WindowInfo, WrapRequestContextHandler, ZoomCommand,
};
use gpui::{
    div, point, prelude::FluentBuilder as _, px, relative, surface, AnyElement, App, Bounds,
    Context, Element, ElementId, Focusable, GlobalElementId, Hitbox, HitboxBehavior, ImageSource,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, Pixels,
    Render, ScrollDelta, ScrollWheelEvent, Style, Styled, StyledImage, Window,
};

use self::shared::{Frame, Shared};
use crate::{Error, RuntimeOptions, WebviewOptions};

/// Pixels to scroll per wheel line, used to convert gpui's `ScrollDelta::Lines`.
const LINE_HEIGHT: f32 = 20.;

/// The process-wide CEF runtime, as a cloneable handle.
///
/// Starting CEF is split in two:
///
/// 1. [`init`] — at the top of `main`. Loads the framework and handles the case
///    where this process was spawned as a CEF child process.
/// 2. [`Runtime::start`] — inside the `Application::run` closure. This is what
///    actually calls `cef_initialize`.
///
/// The split exists because of `NSApp`. macOS has exactly one `NSApplication`
/// per process, and it is instantiated as **whichever class calls
/// `sharedApplication` first**. Initializing CEF first yields a plain
/// `NSApplication`, and gpui then crashes because the instance it gets back has
/// none of its own ivars. gpui has to create `NSApp` before CEF is initialized.
///
/// The handle is cloneable so that moving it into a closure does not shorten its
/// life. Handing the value itself to the `Application::run` closure would run
/// `cef_shutdown()` **the moment the closure returns** — that is, right after
/// startup — killing Chromium mid-launch with a SIGTRAP.
#[derive(Clone)]
pub struct Runtime(Rc<RuntimeInner>);

struct RuntimeInner {
    // Handle to the dlopen'd framework. Dropping it takes CEF down with it.
    _loader: LibraryLoader,
    app: RefCell<cef::App>,
    options: RuntimeOptions,
    started: Cell<bool>,
}

impl Runtime {
    /// Calls `cef_initialize`. Call it exactly once, **inside the
    /// `gpui::Application::run` closure** and before creating the first
    /// [`Webview`].
    ///
    /// `cx` pins the call site to "after gpui has created `NSApp`", and is
    /// kept for checking on gpui after a caught panic (see `crate::panics`).
    pub fn start(&self, cx: &mut App) -> crate::Result<()> {
        if self.0.started.replace(true) {
            return Ok(());
        }
        pump::set_app(cx.to_async());

        // Retrofit CefAppProtocol onto gpui's NSApplication subclass. Without
        // this, a CHECK inside cef_initialize takes the process down.
        if let Err(err) = nsapp::adopt_cef_app_protocol() {
            return Err(Error::Backend(err.to_string()));
        }
        if let Err(err) = nsapp::hold_termination() {
            return Err(Error::Backend(err.to_string()));
        }

        let args = CommandLineArgs::new(self.0.options.ignore_command_line);
        let mut settings = Settings {
            windowless_rendering_enabled: 1,
            // gpui owns the event loop — gpui is what calls [NSApp run]. Without
            // external_message_pump, CEF builds a message pump that assumes it
            // drives NSApplication's run loop itself, and Chromium then trips a
            // CHECK that takes the whole process down.
            multi_threaded_message_loop: 0,
            external_message_pump: 1,
            // Belt and braces with `CommandLineArgs`: CEF clears what the
            // process was started with before our own switches go on.
            command_line_args_disabled: self.0.options.ignore_command_line.into(),
            ..Default::default()
        };
        if let Some(log_file) = &self.0.options.log_file {
            settings.log_file = log_file.to_string_lossy().as_ref().into();
            settings.log_severity = cef::LogSeverity::VERBOSE;
        }
        if let Some(cache) = &self.0.options.cache_path {
            settings.root_cache_path = cache.to_string_lossy().as_ref().into();
            settings.cache_path = cache.to_string_lossy().as_ref().into();
        }
        if !self.0.options.accept_languages.is_empty() {
            let languages = self.0.options.accept_languages.join(",");
            settings.accept_language_list = languages.as_str().into();
        }
        if let Some((service, account)) = &self.0.options.keychain_item {
            settings.keychain_service_name = service.as_str().into();
            settings.keychain_account_name = account.as_str().into();
        }

        let mut app = self.0.app.borrow_mut();
        if initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(&mut *app),
            std::ptr::null_mut(),
        ) != 1
        {
            // A second launch is not a failure: Chromium's process singleton
            // passed the command line to the copy that is running (see
            // `on_already_running_app_relaunch`) and asks this one to go.
            let notified = cef::sys::cef_resultcode_t::CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED;
            return Err(match cef::get_exit_code() == notified as i32 {
                true => Error::AlreadyRunning,
                false => Error::Initialize,
            });
        }

        // Now that CEF is up: a CEF built with our patches hands over the
        // password manager's save prompt, and any other has nothing to find.
        let framework = std::env::current_exe()
            .ok()
            .and_then(|exe| framework_binary(&exe));
        if let Some(framework) = framework {
            passwords::connect(&framework);
            float::connect(&framework);
        }

        // CEF does nothing between pages unless it is driven, and there may
        // be no page for a long while: after a crash every tab comes back
        // asleep. The pump used to start with the first webview, so until a
        // tab was woken Chromium answered nothing, its helper processes gave
        // up waiting for it, and no extension loaded, Orbit's own included.
        pump::ensure_running();

        Ok(())
    }

    /// Puts cookies in the browser's store — the one every [`Webview`] shares,
    /// kept under [`RuntimeOptions::cache_path`] when that is set — and says
    /// how many it accepted. Call it after [`Runtime::start`].
    ///
    /// The store may turn a cookie down (a domain that does not match its URL,
    /// say); that one is skipped rather than failing the rest.
    pub fn set_cookies(&self, cookies: &[crate::CookieSpec]) -> crate::Result<usize> {
        use cef::ImplCookieManager as _;

        if !self.0.started.get() {
            return Err(Error::Backend("set_cookies() called before start()".into()));
        }
        let manager = cef::cookie_manager_get_global_manager(None)
            .ok_or_else(|| Error::Backend("no cookie store".into()))?;
        let mut accepted = 0;
        for spec in cookies {
            let cookie = cef_cookie(spec);
            let url = CefString::from(spec.url.as_str());
            if manager.set_cookie(Some(&url), Some(&cookie), None) != 0 {
                accepted += 1;
            }
        }
        Ok(accepted)
    }

    /// Hears what happens to the browser as a whole: downloads, and being
    /// launched again. Called on the main thread with gpui's App free.
    pub fn on_event(&self, listener: impl FnMut(crate::RuntimeEvent) + 'static) {
        pump::set_runtime_listener(Box::new(listener));
    }

    /// Does `action` to a download. Ones already over are ignored.
    pub fn control_download(&self, id: u32, action: crate::DownloadAction) {
        page::control_download(id, action);
    }

    /// Forgets what Chromium decided for `url` in every profile. A prompt that
    /// was answered is kept by Chromium as well, and left alone, a site whose
    /// permission was revoked would go on getting its old answer without
    /// anyone being asked.
    pub fn forget_site_permissions(&self, url: &str) {
        let contexts = PROFILES.with(|profiles| {
            let profiles = profiles.borrow();
            let global = cef::request_context_get_global_context();
            profiles
                .values()
                .map(|profile| profile.context.clone())
                .chain(global)
                .collect::<Vec<_>>()
        });
        let url = url.into();
        for context in contexts {
            for kind in media::REMEMBERED_SETTINGS {
                context.set_content_setting(
                    Some(&url),
                    Some(&url),
                    kind,
                    cef::ContentSettingValues::DEFAULT,
                );
            }
        }
    }

    /// Keystrokes, in gpui binding syntax, taken from every page before it
    /// sees them, on top of its own [`WebviewOptions::reserved_shortcuts`].
    /// Replaces the last list. They can change while pages are open.
    pub fn reserve_shortcuts(&self, shortcuts: &[String]) {
        let parsed = shortcuts
            .iter()
            .filter_map(|shortcut| gpui::Keystroke::parse(shortcut).ok())
            .collect();
        shared::set_every_page_shortcuts(parsed);
    }

    /// Keystrokes taken from every page like those of
    /// [`Self::reserve_shortcuts`], but only until the user next types into a
    /// field on a page: from then on they are the page's again, and
    /// [`Self::reserved_until_typing`] says so. Replaces the last list.
    ///
    /// For a key that means one thing to the browser right after something
    /// was done in it, and another to a page being written in, like an undo.
    pub fn reserve_until_typing(&self, shortcuts: &[String]) {
        let parsed = shortcuts
            .iter()
            .filter_map(|shortcut| gpui::Keystroke::parse(shortcut).ok())
            .collect();
        shared::set_until_typing_shortcuts(parsed);
    }

    /// Whether the keystrokes of [`Self::reserve_until_typing`] are still
    /// being taken: some were asked for, and nothing has been typed since.
    pub fn reserved_until_typing(&self) -> bool {
        shared::has_until_typing_shortcuts()
    }

    /// Shuts CEF down. Call this once `gpui::Application::run` has returned.
    ///
    /// This drops one handle; `cef_shutdown()` runs when the last one goes, so
    /// keeping a clone alive past this call keeps CEF alive too. Quitting the
    /// app normally never gets here, because gpui exits the process from
    /// inside `terminate:`: see `pump::begin_quit`, which covers that.
    pub fn shutdown(self) {}
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if self.started.get() && !pump::is_shut_down() {
            cef::shutdown();
        }
    }
}

/// Loads CEF into the process. Call this **at the top of `main`**, before
/// `gpui_platform::application()`. The actual initialization happens in
/// [`Runtime::start`].
///
/// On macOS the executable has to live inside an `.app` bundle that ships
/// `Frameworks/Chromium Embedded Framework.framework` — the layout `xtask`
/// produces.
pub fn init(options: RuntimeOptions) -> crate::Result<Runtime> {
    // Checked before anything is loaded: CEF's own loader does not report a
    // missing framework, it stops the process — and an app run with
    // `cargo run`, outside its bundle, should get an error it can carry on
    // without rather than a crash at launch.
    let exe = std::env::current_exe().map_err(|e| Error::LibraryLoad(e.to_string()))?;
    if framework_binary(&exe).is_none() {
        return Err(Error::LibraryLoad(exe.display().to_string()));
    }

    // Loading the framework and running execute_process twice is not something
    // CEF expects, and the failure mode is a confusing crash much later.
    static INITIALIZED: AtomicBool = AtomicBool::new(false);
    if INITIALIZED.swap(true, Ordering::SeqCst) {
        return Err(Error::Backend("gpui_cef::init() called twice".into()));
    }

    // Before Chromium starts: it takes these file descriptors as it comes up.
    if options.extensions_enabled {
        devtools_pipe::open().map_err(Error::Backend)?;
    }

    let loader = LibraryLoader::new(&exe, false);
    if !loader.load() {
        return Err(Error::LibraryLoad(exe.display().to_string()));
    }

    // Pin the API version. This has to happen before any handler is registered.
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);

    DEV_SWITCHES.store(options.dev_switches, Ordering::Relaxed);
    let args = CommandLineArgs::new(options.ignore_command_line);
    let mut app = handlers::GpuiCefApp::new(handlers::AppConfig {
        remote_debugging_port: options.remote_debugging_port,
        log_to_stderr: options.log_to_stderr,
        extensions_enabled: options.extensions_enabled,
        extensions: options.extensions.clone(),
        use_keychain: options.use_keychain,
        spellcheck_languages: options.spellcheck_languages.clone(),
        plain_arguments: options.ignore_command_line.then(|| {
            let argv: Vec<String> = std::env::args_os()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            crate::options::plain_arguments(&argv)
        }),
    });

    // Returns -1 in the browser process, which is what this one is. Child
    // processes run a separate binary (`*_helper`), so they never get here.
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if code != -1 {
        // Spawned as a child process after all — exit with whatever CEF wants.
        std::process::exit(code);
    }

    DOWNLOAD_DIR.with(|dir| *dir.borrow_mut() = options.download_dir.clone());

    Ok(Runtime(Rc::new(RuntimeInner {
        _loader: loader,
        app: RefCell::new(app),
        options,
        started: Cell::new(false),
    })))
}

/// The browser process's command line as Chromium is given it: all of it,
/// or with [`RuntimeOptions::ignore_command_line`] only the program's path.
/// `main_args` points into the two lists, so they live as long as it does.
struct CommandLineArgs {
    _strings: Vec<std::ffi::CString>,
    _pointers: Vec<*mut std::ffi::c_char>,
    main_args: cef::MainArgs,
}

impl CommandLineArgs {
    fn new(program_only: bool) -> Self {
        use std::os::unix::ffi::OsStringExt as _;

        let strings: Vec<std::ffi::CString> = std::env::args_os()
            .take(if program_only { 1 } else { usize::MAX })
            // The kernel hands out C strings, so none has a NUL inside.
            .filter_map(|argument| std::ffi::CString::new(argument.into_vec()).ok())
            .collect();
        let mut pointers: Vec<*mut std::ffi::c_char> = strings
            .iter()
            .map(|string| string.as_ptr().cast_mut())
            .chain([std::ptr::null_mut()])
            .collect();
        let main_args = cef::MainArgs {
            argc: (pointers.len() - 1) as i32,
            argv: pointers.as_mut_ptr(),
        };
        Self {
            _strings: strings,
            _pointers: pointers,
            main_args,
        }
    }

    fn as_main_args(&self) -> &cef::MainArgs {
        &self.main_args
    }
}

thread_local! {
    /// See [`RuntimeOptions::download_dir`].
    static DOWNLOAD_DIR: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
    /// Each profile's request context. CEF wants one per folder, however many
    /// pages use it.
    static PROFILES: RefCell<HashMap<std::path::PathBuf, Profile>> =
        RefCell::new(HashMap::new());
    /// Popups that have opened and are waiting to be adopted.
    static POPUPS: RefCell<HashMap<crate::PopupId, ReadyPopup>> = RefCell::new(HashMap::new());
    static NEXT_POPUP: Cell<u64> = const { Cell::new(1) };
}

fn download_dir() -> std::path::PathBuf {
    DOWNLOAD_DIR
        .with(|dir| dir.borrow().clone())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join("Downloads"))
        })
        .unwrap_or_else(std::env::temp_dir)
}

/// A profile opened this run. Chromium loads it in the background, and until
/// then a page cannot be made in it: `CreateBrowserSync` returns nothing for a
/// request context that is not ready.
struct Profile {
    context: RequestContext,
    loaded: Arc<AtomicBool>,
}

wrap_request_context_handler! {
    struct ProfileLoaded {
        loaded: Arc<AtomicBool>,
    }

    impl RequestContextHandler {
        fn on_request_context_initialized(&self, _context: Option<&mut RequestContext>) {
            self.loaded.store(true, Ordering::Release);
        }
    }
}

fn context_settings(cache_path: Option<&std::path::Path>) -> RequestContextSettings {
    RequestContextSettings {
        cache_path: cache_path
            .map(|path| path.to_string_lossy().as_ref().into())
            .unwrap_or_default(),
        persist_session_cookies: 1,
        ..Default::default()
    }
}

/// Cookies and site data kept in memory, for the pages given it (see
/// [`WebviewOptions::ephemeral_store`]). Gone when the last of them closes
/// and every copy of this has been dropped.
#[derive(Clone)]
pub struct EphemeralStore(RequestContext);

impl EphemeralStore {
    /// `None` before [`Runtime::start`].
    pub fn new() -> Option<Self> {
        request_context_create_context(Some(&context_settings(None)), None).map(Self)
    }
}

impl std::fmt::Debug for EphemeralStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralStore")
    }
}

/// Starts loading a profile if it has not been, and says whether pages can be
/// made in it yet. See [`WebviewOptions::profile`].
pub fn profile_ready(path: &std::path::Path) -> bool {
    PROFILES.with(|profiles| {
        let mut profiles = profiles.borrow_mut();
        if let Some(profile) = profiles.get(path) {
            return profile.loaded.load(Ordering::Acquire);
        }
        // Its loading takes CEF's message loop, and the first page to open
        // may be waiting for this one.
        pump::ensure_running();
        let loaded = Arc::new(AtomicBool::new(false));
        let mut handler = ProfileLoaded::new(loaded.clone());
        let settings = context_settings(Some(path));
        let context = request_context_create_context(Some(&settings), Some(&mut handler));
        match context {
            Some(context) => {
                profiles.insert(path.to_path_buf(), Profile { context, loaded });
            }
            None => log::error!("could not open the profile at {}", path.display()),
        }
        false
    })
}

/// The request context a webview asks for. `None` is the main profile.
fn request_context(options: &WebviewOptions) -> Option<RequestContext> {
    if options.ephemeral {
        return match &options.ephemeral_store {
            Some(store) => Some(store.0.clone()),
            None => request_context_create_context(Some(&context_settings(None)), None),
        };
    }
    let path = options.profile.as_ref()?;
    if !profile_ready(path) {
        log::error!("{} was used before it finished loading", path.display());
    }
    PROFILES.with(|profiles| {
        let profiles = profiles.borrow();
        profiles.get(path).map(|profile| profile.context.clone())
    })
}

/// What a popup takes after the page that opened it.
#[derive(Clone)]
pub(crate) struct PopupTemplate {
    context_menu: Option<crate::ContextMenuBuilder>,
    reserved_shortcuts: Vec<gpui::Keystroke>,
    corner_radius: f32,
    private: bool,
    answers_requests: bool,
}

/// A popup CEF is about to create.
pub(crate) struct PopupSeed {
    id: crate::PopupId,
    /// CEF's id for it, among its opener's.
    cef_id: i32,
    opener: Weak<Shared>,
    url: String,
    disposition: crate::Disposition,
    /// The width and height the page asked for.
    size: Option<(i32, i32)>,
    shared: Rc<Shared>,
    media: Rc<media::MediaState>,
    page: Rc<page::PageState>,
    template: Option<PopupTemplate>,
}

impl PopupSeed {
    /// Sets up the state of a popup of `opener`, which keeps it until CEF
    /// says the browser exists.
    pub(crate) fn prepare(
        opener: &Rc<Shared>,
        cef_id: i32,
        url: String,
        disposition: crate::Disposition,
        size: Option<(i32, i32)>,
    ) -> Handoff {
        let id = crate::PopupId(NEXT_POPUP.with(|next| next.replace(next.get() + 1)));
        let template = opener.popup_template();
        let context_menu = template.as_ref().and_then(|template| template.context_menu);
        let shared = Shared::new(url.clone());
        if let Some(template) = &template {
            shared.set_reserved_shortcuts(template.reserved_shortcuts.clone());
            shared.set_popup_template(template.clone());
        }
        let media = media::MediaState::new(shared.clone());
        let private = template.as_ref().is_some_and(|template| template.private);
        let answers_requests = template
            .as_ref()
            .is_some_and(|template| template.answers_requests);
        let page = page::PageState::new(
            shared.clone(),
            context_menu,
            download_dir(),
            private,
            answers_requests,
        );
        let handoff = Handoff {
            shared: shared.clone(),
            media: media.clone(),
            page: page.clone(),
        };
        opener.popup_creating(cef_id, &shared);
        shared.clone().set_popup_seed(Self {
            id,
            cef_id,
            opener: Rc::downgrade(opener),
            url,
            disposition,
            size,
            shared,
            media,
            page,
            template,
        });
        handoff
    }
}

/// What CEF is given for a popup.
pub(crate) struct Handoff {
    shared: Rc<Shared>,
    media: Rc<media::MediaState>,
    page: Rc<page::PageState>,
}

impl Handoff {
    pub(crate) fn client(self) -> cef::Client {
        handlers::GpuiCefClient::build(self.shared, self.media, self.page)
    }
}

/// A popup that exists, hidden, until a webview takes it over.
struct ReadyPopup {
    shared: Rc<Shared>,
    media: Rc<media::MediaState>,
    page: Rc<page::PageState>,
    browser: Browser,
    corner_radius: f32,
    size: Option<(i32, i32)>,
}

/// CEF has created the browser for `shared`. If it is a popup, wraps its view
/// and tells the page that opened it.
pub(crate) fn popup_created(shared: &Rc<Shared>, browser: &mut Browser) {
    let Some(seed) = shared.take_popup_seed() else {
        return;
    };
    shared.set_browser(browser.clone());
    let corner_radius = seed
        .template
        .as_ref()
        .map_or(0., |template| template.corner_radius);
    match browser
        .host()
        .and_then(|host| native::NativeView::wrap(host.window_handle(), corner_radius))
    {
        Some(view) => {
            view.set_hidden(true);
            shared.set_native_view(view);
            swipe::register(shared);
        }
        None => log::error!("CEF created no native view for a popup"),
    }
    POPUPS.with(|popups| {
        popups.borrow_mut().insert(
            seed.id,
            ReadyPopup {
                shared: seed.shared,
                media: seed.media,
                page: seed.page,
                browser: browser.clone(),
                corner_radius,
                size: seed.size,
            },
        );
    });
    match seed.opener.upgrade() {
        Some(opener) => {
            opener.popup_created(seed.cef_id);
            opener.push_event(crate::WebviewEvent::PopupOpened {
                popup: seed.id,
                url: seed.url,
                disposition: seed.disposition,
            });
        }
        // Its opener closed in the meantime.
        None => Webview::decline(seed.id),
    }
}

/// How long a WebKit page asked to float a video has to bring it up before
/// it counts as not floating.
const WEBKIT_FLOAT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A webview, as a gpui entity.
///
/// Build it with
/// `cx.new(|cx| Webview::new(window, cx, WebviewOptions::url("https://example.com")))`
/// and place it like any other element.
pub struct Webview {
    shared: Rc<Shared>,
    browser: Option<Browser>,
    focus_handle: gpui::FocusHandle,
    corner_radius: Pixels,
    /// Printable keys reach GPUI before AppKit asks the input client what text
    /// they produce. Hold one until `insertText` or `setMarkedText` decides
    /// whether this is ordinary text or IME composition.
    pending_printable_key: Option<gpui::Keystroke>,
    /// Device permission requests and what the page is capturing.
    media: Rc<media::MediaState>,
    /// Everything else the page is waiting on the user for.
    page: Rc<page::PageState>,
    _pump: pump::Registration,
    _focus_subscriptions: [gpui::Subscription; 2],
}

impl Webview {
    /// Creates the webview and starts loading the first page.
    pub fn new(window: &mut Window, cx: &mut Context<Self>, options: WebviewOptions) -> Self {
        let shared = Shared::new(options.url.clone());
        // Provisional size until layout runs. CEF refuses to create a browser
        // with a zero-sized view.
        shared.set_layout(
            Bounds {
                origin: point(px(0.), px(0.)),
                size: window.viewport_size(),
            },
            window.scale_factor(),
            None,
        );

        let parent_view = if options.windowed {
            let parent = native::parent_view(window);
            if parent.is_none() {
                log::error!("no native view to embed in; falling back to off-screen rendering");
            }
            parent
        } else {
            None
        };
        if options.engine == crate::Engine::WebKit {
            if let Some(webkit) = Self::new_webkit(&shared, parent_view, &options, window, cx) {
                return webkit;
            }
            log::error!("no WebKit page could be made; the page is Chromium's instead");
        }
        let accelerated = options.accelerated && parent_view.is_none();
        let window_info = match parent_view {
            Some(parent_view) => {
                let size = window.viewport_size();
                WindowInfo {
                    parent_view,
                    // Placed properly once layout runs (see `native`).
                    bounds: cef::Rect {
                        x: 0,
                        y: 0,
                        width: f32::from(size.width) as i32,
                        height: f32::from(size.height) as i32,
                    },
                    // Alloy: a bare page with no Chrome UI or Chrome keyboard
                    // shortcuts of its own; the app provides those.
                    runtime_style: cef::RuntimeStyle::ALLOY,
                    ..Default::default()
                }
            }
            None => WindowInfo {
                windowless_rendering_enabled: 1,
                // Receive frames through a shared texture (IOSurface).
                shared_texture_enabled: accelerated as _,
                // With a shared texture we also drive frame production ourselves.
                external_begin_frame_enabled: accelerated as _,
                ..Default::default()
            },
        };
        shared.set_reserved_shortcuts(
            options
                .reserved_shortcuts
                .iter()
                .filter_map(|shortcut| match gpui::Keystroke::parse(shortcut) {
                    Ok(keystroke) => Some(keystroke),
                    Err(error) => {
                        log::warn!("ignoring reserved shortcut {shortcut:?}: {error}");
                        None
                    }
                })
                .collect(),
        );

        let browser_settings = BrowserSettings {
            windowless_frame_rate: options.frame_rate,
            background_color: if options.transparent {
                0
            } else {
                0xFF_FF_FF_FF
            },
            ..Default::default()
        };

        shared.set_message_source(options.message_source.clone());
        let media = media::MediaState::new(shared.clone());
        let page = page::PageState::new(
            shared.clone(),
            options.context_menu,
            download_dir(),
            options.ephemeral,
            options.answers_requests,
        );
        shared.set_popup_template(PopupTemplate {
            context_menu: options.context_menu,
            reserved_shortcuts: shared.reserved_shortcuts(),
            corner_radius: options.corner_radius,
            private: options.ephemeral,
            answers_requests: options.answers_requests,
        });
        let mut client =
            handlers::GpuiCefClient::build(shared.clone(), media.clone(), page.clone());
        let mut context = request_context(&options);
        let browser = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&options.url.as_str().into()),
            Some(&browser_settings),
            None,
            context.as_mut(),
        );

        match browser.clone() {
            Some(browser) => shared.set_browser(browser),
            None => log::error!("cef_browser_host_create_browser_sync() returned null"),
        }
        if parent_view.is_some() {
            let view = shared.host().and_then(|host| {
                native::NativeView::wrap(host.window_handle(), options.corner_radius)
            });
            match view {
                Some(view) => {
                    // Now rather than from the pump: until then it covers the
                    // window.
                    view.set_hidden(options.hidden);
                    shared.set_native_view(view);
                    swipe::register(&shared);
                    // Out of sight until its first document is in: see
                    // `Shared::veil`. Never for long, whatever happens.
                    shared.veil(VEIL_LONGEST);
                }
                None => log::error!("CEF created no native view for a windowed browser"),
            }
        }
        if options.hidden {
            if let Some(host) = shared.host() {
                host.was_hidden(1);
            }
        }
        Self::finish(
            shared,
            media,
            page,
            browser,
            accelerated,
            options.corner_radius,
            window,
            cx,
        )
    }

    /// A page in WebKit: its view goes where a Chromium page's would, in
    /// the same clip, and the pump lays it out and follows what it shows.
    /// There is no browser of CEF's behind it, so what is asked of one does
    /// nothing. `None` if it could not be made, with `shared` untouched.
    fn new_webkit(
        shared: &Rc<Shared>,
        parent_view: Option<*mut std::ffi::c_void>,
        options: &WebviewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Self> {
        let parent_view = parent_view?;
        let size = window.viewport_size();
        let size = (f32::from(size.width) as f64, f32::from(size.height) as f64);
        let page = webkit::WebKitPage::create(parent_view, size, &options.url, shared)?;
        let Some(view) = native::NativeView::wrap(page.view_ptr(), options.corner_radius) else {
            page.dispose();
            return None;
        };
        view.set_hidden(options.hidden);
        shared.set_native_view(view);
        shared.set_webkit(page);
        shared.set_reserved_shortcuts(
            options
                .reserved_shortcuts
                .iter()
                .filter_map(|shortcut| gpui::Keystroke::parse(shortcut).ok())
                .collect(),
        );
        shared.set_load_state(true, false, false);
        let media = media::MediaState::new(shared.clone());
        let page_state = page::PageState::new(
            shared.clone(),
            options.context_menu,
            download_dir(),
            options.ephemeral,
            options.answers_requests,
        );
        Some(Self::finish(
            shared.clone(),
            media,
            page_state,
            None,
            false,
            options.corner_radius,
            window,
            cx,
        ))
    }

    /// Makes a webview of a popup the page opened (see
    /// [`crate::WebviewEvent::PopupOpened`]), which then shows wherever it is
    /// laid out. `None` if it has gone in the meantime.
    pub fn adopt(
        popup: crate::PopupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Self> {
        let popup = POPUPS.with(|popups| popups.borrow_mut().remove(&popup))?;
        let ReadyPopup {
            shared,
            media,
            page,
            browser,
            corner_radius,
            size: _,
        } = popup;
        shared.set_layout(
            Bounds {
                origin: point(px(0.), px(0.)),
                size: window.viewport_size(),
            },
            window.scale_factor(),
            native::parent_view(window),
        );
        shared.request_native_hidden(false);
        Some(Self::finish(
            shared,
            media,
            page,
            Some(browser),
            false,
            corner_radius,
            window,
            cx,
        ))
    }

    /// Whether `popup` is still there to adopt. `adopt` builds a webview from
    /// inside `cx.new`, which has no way of coming back empty handed.
    pub fn can_adopt(popup: crate::PopupId) -> bool {
        POPUPS.with(|popups| popups.borrow().contains_key(&popup))
    }

    /// The width and height the page asked for when it opened `popup`, for
    /// what that is worth: they come from the page.
    pub fn popup_size(popup: crate::PopupId) -> Option<(i32, i32)> {
        POPUPS.with(|popups| popups.borrow().get(&popup).and_then(|popup| popup.size))
    }

    /// Closes a popup instead of adopting it.
    pub fn decline(popup: crate::PopupId) {
        if let Some(popup) = POPUPS.with(|popups| popups.borrow_mut().remove(&popup)) {
            popup.shared.close_for_quit();
        }
    }

    /// The part of making a webview that is the same for a new page and a
    /// popup.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        shared: Rc<Shared>,
        media: Rc<media::MediaState>,
        page: Rc<page::PageState>,
        browser: Option<Browser>,
        accelerated: bool,
        corner_radius: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(host) = shared.host() {
            let mut observer = handlers::GpuiCefTargetObserver::new(shared.clone());
            shared.set_target_observer(host.add_dev_tools_message_observer(Some(&mut observer)));
            host.execute_dev_tools_method(0, Some(&"Target.getTargetInfo".into()), None);
        }

        let pump = pump::register(
            shared.clone(),
            media.clone(),
            page.clone(),
            accelerated,
            cx.entity().downgrade(),
            window.window_handle(),
            cx.to_async(),
        );

        let focus_handle = cx.focus_handle();
        let focus_subscriptions = Self::follow_focus(&focus_handle, window, cx);

        Self {
            shared,
            browser,
            focus_handle,
            corner_radius: px(corner_radius),
            pending_printable_key: None,
            _pump: pump,
            media,
            page,
            _focus_subscriptions: focus_subscriptions,
        }
    }

    /// CEF has to be told when focus moves, or a caret keeps blinking in the
    /// page after the user clicks something else in the app.
    fn follow_focus(
        focus_handle: &gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [gpui::Subscription; 2] {
        [
            cx.on_focus_in(focus_handle, window, |this, _, _| {
                input_trace("focus in");
                this.set_browser_focus(true)
            }),
            cx.on_focus_out(focus_handle, window, |this, _, _, _| {
                input_trace("focus out");
                this.set_browser_focus(false)
            }),
        ]
    }

    fn set_browser_focus(&self, focused: bool) {
        if let Some(host) = self.host() {
            host.set_focus(focused as i32);
        }
        if self.shared.is_windowed() {
            // In windowed mode the keyboard follows AppKit's first responder,
            // not CEF's focus flag.
            self.shared.request_native_keyboard(focused);
        }
    }

    /// The page's DevTools target id, shortly after it is created. Chromium
    /// knows it by this everywhere, so it is how to find a page's `tabId`:
    /// CEF documents its browser id as that, but for Alloy-style pages the
    /// two differ.
    pub fn target_id(&self) -> Option<String> {
        self.shared.target_id()
    }

    /// Navigates to another URL.
    pub fn load_url(&self, url: &str) {
        if let Some(page) = self.shared.webkit() {
            return page.load_url(url);
        }
        if let Some(frame) = self.browser.as_ref().and_then(|b| b.main_frame()) {
            frame.load_url(Some(&url.into()));
        }
    }

    /// Reloads the current page.
    pub fn reload(&self) {
        if let Some(page) = self.shared.webkit() {
            return page.reload(false);
        }
        if let Some(browser) = &self.browser {
            browser.reload();
        }
    }

    /// Goes back in history.
    pub fn go_back(&self) {
        if let Some(page) = self.shared.webkit() {
            return page.go_back();
        }
        if let Some(browser) = &self.browser {
            browser.go_back();
        }
    }

    /// Goes forward in history.
    pub fn go_forward(&self) {
        if let Some(page) = self.shared.webkit() {
            return page.go_forward();
        }
        if let Some(browser) = &self.browser {
            browser.go_forward();
        }
    }

    /// Which engine the page is in.
    pub fn engine(&self) -> crate::Engine {
        match self.shared.webkit() {
            Some(_) => crate::Engine::WebKit,
            None => crate::Engine::Chromium,
        }
    }

    /// The current page title.
    pub fn title(&self) -> String {
        self.shared.title()
    }

    /// The page's icon, once it has been downloaded.
    pub fn favicon(&self) -> Option<std::sync::Arc<gpui::RenderImage>> {
        self.shared.favicon()
    }

    /// The current URL.
    pub fn url(&self) -> String {
        self.shared.url()
    }

    /// Whether a page is currently loading.
    pub fn is_loading(&self) -> bool {
        self.shared.is_loading()
    }

    /// Whether there is history to go back to.
    pub fn can_go_back(&self) -> bool {
        self.shared.can_go_back()
    }

    /// Whether there is history to go forward to.
    pub fn can_go_forward(&self) -> bool {
        self.shared.can_go_forward()
    }

    /// Runs JavaScript in the page.
    pub fn eval(&self, script: &str) {
        if let Some(page) = self.shared.webkit() {
            return page.eval(script);
        }
        if let Some(frame) = self.browser.as_ref().and_then(|b| b.main_frame()) {
            frame.execute_java_script(Some(&script.into()), None, 0);
        }
    }

    /// Runs JavaScript in the page and every frame in it. Cross-origin frames
    /// are out of [`Self::eval`]'s reach, however much of the page they are.
    pub fn eval_in_all_frames(&self, script: &str) {
        let Some(browser) = &self.browser else { return };
        let mut frames = cef::CefStringList::new();
        browser.frame_identifiers(Some(&mut frames));
        for id in handlers::strings(&frames) {
            if let Some(frame) = browser.frame_by_identifier(Some(&id.as_str().into())) {
                frame.execute_java_script(Some(&script.into()), None, 0);
            }
        }
    }

    /// Runs JavaScript in the page's main frame as if the user had just
    /// clicked there, for what a page may only do then, such as starting
    /// Picture in Picture.
    ///
    /// The page is left free to act on that click for a few seconds, the same
    /// as after a real one: it could open a window. So this is for a moment
    /// the user chose, not for whenever a page would like one.
    ///
    /// WebKit runs every script it is handed this way already.
    pub fn eval_as_user(&self, script: &str) {
        use cef::ImplDictionaryValue as _;
        // In our own world, where the page cannot change what the script
        // calls, and still as the user's gesture.
        if let Some(page) = self.shared.webkit() {
            return page.eval_in_our_world(script);
        }
        let (Some(host), Some(mut params)) = (self.host(), cef::dictionary_value_create()) else {
            return;
        };
        params.set_string(Some(&"expression".into()), Some(&script.into()));
        params.set_bool(Some(&"userGesture".into()), 1);
        host.execute_dev_tools_method(0, Some(&"Runtime.evaluate".into()), Some(&mut params));
    }

    /// Stops the current load.
    pub fn stop(&self) {
        if let Some(page) = self.shared.webkit() {
            return page.stop();
        }
        if let Some(browser) = &self.browser {
            browser.stop_load();
        }
    }

    /// Reloads the current page, bypassing the cache.
    pub fn reload_ignoring_cache(&self) {
        if let Some(page) = self.shared.webkit() {
            return page.reload(true);
        }
        if let Some(browser) = &self.browser {
            browser.reload_ignore_cache();
        }
    }

    /// Steps the page zoom the way Chrome's Cmd-+, Cmd-- and Cmd-0 do.
    /// The page's zoom as a factor of its normal size: 1 is 100%.
    pub fn zoom_factor(&self) -> f64 {
        if let Some(page) = self.shared.webkit() {
            return page.magnification();
        }
        self.host()
            .map_or(1., |host| ZOOM_STEP.powf(host.zoom_level()))
    }

    /// Zooms the page to `factor` of its normal size: below 1 lays it out in
    /// more CSS pixels than it has room for, and shrinks it to fit.
    pub fn set_zoom_factor(&self, factor: f64) {
        if let Some(page) = self.shared.webkit() {
            return page.set_magnification(factor.clamp(0.25, 5.));
        }
        if let Some(host) = self.host() {
            host.set_zoom_level(factor.max(0.25).ln() / ZOOM_STEP.ln());
        }
    }

    pub fn zoom(&self, zoom: crate::Zoom) {
        if let Some(page) = self.shared.webkit() {
            let now = page.magnification();
            return page.set_magnification(match zoom {
                crate::Zoom::In => (now * 1.1).min(5.),
                crate::Zoom::Out => (now / 1.1).max(0.25),
                crate::Zoom::Reset => 1.,
            });
        }
        let Some(host) = self.host() else { return };
        host.zoom(match zoom {
            crate::Zoom::In => ZoomCommand::IN,
            crate::Zoom::Out => ZoomCommand::OUT,
            crate::Zoom::Reset => ZoomCommand::RESET,
        });
    }

    /// Highlights matches of `text` and scrolls to the next one, or the
    /// previous one when `forward` is false. Call again with the same text to
    /// step through matches.
    pub fn find(&self, text: &str, forward: bool) {
        let Some(host) = self.host() else { return };
        if text.is_empty() {
            host.stop_finding(1);
            return;
        }
        host.find(Some(&text.into()), forward as _, 0, 1);
    }

    /// Ends a find, clearing the highlights.
    pub fn stop_finding(&self) {
        self.page.clear_find_result();
        if let Some(host) = self.host() {
            host.stop_finding(1);
        }
    }

    /// Opens Chrome DevTools for this page in a separate window.
    pub fn show_dev_tools(&self) {
        if let Some(host) = self.host() {
            host.show_dev_tools(Some(&WindowInfo::default()), None, None, None);
        }
    }

    /// Opens Chrome DevTools on the element at `x`, `y`, in the page's
    /// coordinates.
    pub fn inspect_at(&self, x: i32, y: i32) {
        if let Some(host) = self.host() {
            let at = cef::Point { x, y };
            host.show_dev_tools(Some(&WindowInfo::default()), None, None, Some(&at));
        }
    }

    /// Device requests the page is waiting on, oldest first. The webview
    /// notifies its observers when this changes.
    pub fn permission_requests(&self) -> Vec<crate::PermissionRequest> {
        self.media.requests()
    }

    /// Allows or blocks request `id` (see [`Self::permission_requests`]).
    pub fn answer_permission(&self, id: u64, allow: bool) {
        self.media.answer(id, allow);
    }

    /// Puts a request of the application's own among
    /// [`Self::permission_requests`], for what CEF does not ask about, and
    /// returns its id. [`Self::answer_permission`] only takes it off the
    /// list: acting on the answer is up to whoever answers.
    pub fn ask_permission(&self, origin: &str, wants: crate::MediaPermissions) -> u64 {
        self.media.ask(origin.to_string(), wants)
    }

    /// Takes back a request from [`Self::ask_permission`].
    pub fn withdraw_permission(&self, id: u64) {
        self.media.withdraw(id);
    }

    /// Which devices the page is capturing. The webview notifies its
    /// observers when this changes.
    pub fn media_access(&self) -> crate::MediaAccess {
        self.media.access()
    }

    /// Silences the page's sound, or lets it play again.
    pub fn set_audio_muted(&self, muted: bool) {
        if let Some(host) = self.host() {
            host.set_audio_muted(muted as _);
        }
    }

    pub fn is_audio_muted(&self) -> bool {
        self.host().is_some_and(|host| host.is_audio_muted() != 0)
    }

    /// What the page is waiting on the user for, oldest first. The webview
    /// notifies its observers when this changes.
    pub fn page_requests(&self) -> Vec<crate::PageRequest> {
        self.page.requests()
    }

    /// Answers request `id` (see [`Self::page_requests`]).
    pub fn answer_page_request(&self, id: u64, answer: crate::PageAnswer) {
        self.page.answer(id, answer);
    }

    /// The password manager's offer to save or update a sign-in on this
    /// page, if one is waiting. The webview notifies its observers when this
    /// changes. Always none on a CEF without the patches in `patches/cef`.
    pub fn password_prompt(&self) -> Option<crate::PasswordPrompt> {
        self.page.passwords.prompt()
    }

    /// Answers prompt `id` (see [`Self::password_prompt`]). One that is no
    /// longer waiting is ignored.
    pub fn answer_password_prompt(&self, id: i32, answer: crate::PasswordAnswer) {
        self.page
            .passwords
            .answer(self.shared.browser_id(), id, answer);
        self.shared.mark_dirty();
    }

    /// What the search in the page has found. The webview notifies its
    /// observers as this changes.
    pub fn find_result(&self) -> crate::FindResult {
        self.page.find_result()
    }

    /// Asks the page to close, running its `beforeunload` first, which can
    /// put up a [`crate::DialogKind::BeforeUnload`] request. It answers with
    /// [`crate::WebviewEvent::CloseRequested`] once it is ready to go; drop
    /// the webview then.
    pub fn close_gracefully(&self) {
        if let Some(host) = self.host() {
            host.close_browser(0);
        }
    }

    /// Takes the page out of fullscreen, as Esc does.
    pub fn exit_fullscreen(&self) {
        if let Some(host) = self.host() {
            host.exit_fullscreen(1);
        }
    }

    /// Opens the system's print dialog for the page.
    pub fn print(&self) {
        if let Some(host) = self.host() {
            host.print();
        }
    }

    /// Writes the page to `path` as a PDF, and reports back with
    /// [`crate::WebviewEvent::PdfSaved`].
    pub fn print_to_pdf(&self, path: &std::path::Path) {
        if let Some(host) = self.host() {
            let path = path.to_string_lossy();
            let mut callback = page::GpuiCefPdfCallback::new(self.shared.clone());
            host.print_to_pdf(
                Some(&path.as_ref().into()),
                Some(&cef::PdfPrintSettings::default()),
                Some(&mut callback),
            );
        }
    }

    /// Downloads `url`, through the same path a clicked link takes.
    pub fn download(&self, url: &str) {
        if let Some(host) = self.host() {
            host.start_download(Some(&url.into()));
        }
    }

    /// Floats the page's playing video, as the browser's own media controls
    /// would: see [`crate::floats_videos`]. Says whether there was one.
    ///
    /// A WebKit page is asked, and floats a video only if one plays with its
    /// sound on: this says it was asked. Whether a video came up shows in
    /// [`Self::video_floats`] a moment later.
    pub fn float_video(&self) -> bool {
        if let Some(page) = self.shared.webkit() {
            self.shared
                .set_webkit_float_asked(Some(std::time::Instant::now()));
            page.eval_in_our_world(float::WEBKIT_FLOAT);
            return true;
        }
        float::float(self.shared.browser_id())
    }

    /// The Picture in Picture command on a WebKit page: puts back what of
    /// it floats, or floats its video, in a world of Orbit's own that the
    /// page's scripts cannot reach. Says whether it was a WebKit page; a
    /// Chromium one is left to the caller.
    pub fn toggle_webkit_float(&self) -> bool {
        let Some(page) = self.shared.webkit() else {
            return false;
        };
        page.eval_in_our_world(float::WEBKIT_TOGGLE);
        true
    }

    /// Whether the page has a video [`Self::float_video`] would float now.
    /// A WebKit page cannot say without being asked: it says yes.
    pub fn can_float_video(&self) -> bool {
        if self.shared.webkit().is_some() {
            return true;
        }
        float::can_float(self.shared.browser_id())
    }

    /// Puts back whatever of the page is floating. Says whether anything was.
    ///
    /// For a WebKit page, only what [`Self::float_video`] floated goes back,
    /// also one still on its way up, and this says whether nothing of the
    /// page floats now: no while it is still up, so asking again in a moment
    /// tells when it is down.
    pub fn unfloat_video(&self) -> bool {
        if let Some(page) = self.shared.webkit() {
            self.shared.set_webkit_float_asked(None);
            page.eval_in_our_world(float::WEBKIT_UNFLOAT);
            return !self.shared.webkit_floating();
        }
        float::unfloat(self.shared.browser_id())
    }

    /// Whether a video of the page floats, or is on its way up: for a WebKit
    /// page, which says so itself. `None` for a Chromium page, which floats
    /// through the browser and is not followed here.
    pub fn video_floats(&self) -> Option<bool> {
        self.shared.webkit()?;
        let asked = self
            .shared
            .webkit_float_asked()
            .is_some_and(|at| at.elapsed() < WEBKIT_FLOAT_WAIT);
        Some(self.shared.webkit_floating() || asked)
    }

    /// Holds the page where it is: its main frame goes nowhere but to the
    /// page `prefix` names (any fragment on it aside), and not to the one it
    /// is on, so no reload, back or forward either, whoever asks, unless it
    /// crashed or failed to load. `None` lets it go again.
    pub fn hold_in_place(&self, prefix: Option<String>) {
        self.page.hold_to(prefix);
    }

    /// Downloads `url` to `path`, rather than into the downloads folder.
    pub fn download_to(&self, url: &str, path: &std::path::Path) {
        self.page.save_next_download(url, path);
        self.download(url);
    }

    /// How the page on show got here. `None` before anything has loaded.
    pub fn page_security(&self) -> Option<crate::PageSecurity> {
        let entry = self.host()?.visible_navigation_entry()?;
        Some(page::page_security(&entry))
    }

    /// Shows the page's source in a new page.
    pub fn view_source(&self) {
        if let Some(frame) = self.browser.as_ref().and_then(|b| b.main_frame()) {
            frame.view_source();
        }
    }

    /// Replaces the word the right-click menu was opened on.
    pub fn replace_misspelling(&self, word: &str) {
        if let Some(host) = self.host() {
            host.replace_misspelling(Some(&word.into()));
        }
    }

    /// Stops flagging `word` as misspelled.
    pub fn add_to_dictionary(&self, word: &str) {
        if let Some(host) = self.host() {
            host.add_word_to_dictionary(Some(&word.into()));
        }
    }

    /// Runs an editing command (copy, paste, ...) on the focused frame.
    pub fn edit(&self, command: crate::EditCommand) {
        let Some(frame) = self.browser.as_ref().and_then(|b| b.focused_frame()) else {
            return;
        };
        match command {
            crate::EditCommand::Undo => frame.undo(),
            crate::EditCommand::Redo => frame.redo(),
            crate::EditCommand::Cut => frame.cut(),
            crate::EditCommand::Copy => frame.copy(),
            crate::EditCommand::Paste => frame.paste(),
            crate::EditCommand::SelectAll => frame.select_all(),
        }
    }

    /// Tells CEF whether the page is on screen. A hidden page stops painting
    /// and throttles its timers, which is what keeps background tabs cheap.
    pub fn set_hidden(&self, hidden: bool) {
        if let Some(host) = self.host() {
            host.was_hidden(hidden as _);
        }
        if self.shared.is_windowed() {
            self.shared.request_native_hidden(hidden);
        }
    }

    /// Windowed: keeps the page at least `size`, or lets it follow the layout
    /// again with `None`. While the page's space animates, holding it at the
    /// largest it will be spares Chromium a relayout every frame: only the
    /// rounded frame around it moves, cutting off what does not fit, and the
    /// page takes its real size once at the end.
    pub fn hold_size(&self, size: Option<gpui::Size<Pixels>>) {
        self.shared.hold_size(size);
    }

    /// Lets gpui draw over the page within `bounds` (window coordinates),
    /// rounded to `corner_radius`: the floating sidebar. A windowed page is a
    /// native view above gpui, so it gets a hole cut there, through which the
    /// page still shows at `page_opacity`, and clicks in it go to gpui.
    /// Off-screen pages are drawn by gpui, which covers them anyway. `None`
    /// takes the hole away.
    pub fn set_overlay(&self, overlay: Option<(gpui::Bounds<Pixels>, Pixels, f32)>) {
        self.shared
            .set_overlay(overlay.map(|(bounds, radius, page_opacity)| {
                (bounds, f32::from(radius), page_opacity.clamp(0., 1.))
            }));
    }

    /// Lets gpui draw over the page in each of `spots` (window coordinates,
    /// with a corner radius) as well: small things that reach out over the
    /// page, like the bubbles of extensions. Nothing of the page shows in
    /// them, and clicks around them go to gpui. They give way to
    /// [`Self::set_overlay`] while that is set. Empty takes them away.
    pub fn set_overlay_spots(&self, spots: Vec<(gpui::Bounds<Pixels>, Pixels)>) {
        self.shared.set_overlay_spots(
            spots
                .into_iter()
                .map(|(bounds, radius)| (bounds, f32::from(radius)))
                .collect(),
        );
    }

    pub fn corner_radius(&self) -> Pixels {
        self.corner_radius
    }

    /// Rounds the page's corners. Windowed pages round their native view;
    /// off-screen ones are drawn rounded.
    pub fn set_corner_radius(&mut self, radius: Pixels) {
        if self.corner_radius != radius {
            self.corner_radius = radius;
            self.shared.set_corner_radius(f32::from(radius));
        }
    }

    /// Windowed: moves the page into `window`, the way laying it out there
    /// would. For a window about to close that the page is still in: it has
    /// to be out before the window goes, which [`Self::is_moving`] tells.
    pub fn move_to_window(&self, window: &Window) {
        if let Some(parent) = native::parent_view(window) {
            self.shared.request_native_parent(parent);
        }
    }

    /// Makes `window` the page's home from now on: a tab moved to another
    /// window, as against a call visiting one. Focus there reaches the page.
    pub fn settle_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to_window(window);
        self._focus_subscriptions = Self::follow_focus(&self.focus_handle, window, cx);
    }

    /// Whether a move to another window (see [`Self::move_to_window`]) has
    /// yet to happen.
    pub fn is_moving(&self) -> bool {
        self.shared.native_parent_pending()
    }

    /// Whether the page is a native view (see [`WebviewOptions::windowed`]),
    /// which gpui cannot draw over.
    pub fn is_windowed(&self) -> bool {
        self.shared.is_windowed()
    }

    fn host(&self) -> Option<BrowserHost> {
        self.browser.as_ref().and_then(|b| b.host())
    }

    fn send_mouse_move(&self, event: &MouseMoveEvent) {
        let Some(host) = self.host() else { return };
        let flags =
            input::with_pressed_button(input::modifiers(&event.modifiers), event.pressed_button);
        let cef_event = input::mouse_event(event.position, self.shared.bounds(), flags);
        host.send_mouse_move_event(Some(&cef_event), 0);
    }

    fn send_mouse_down(&self, event: &MouseDownEvent) {
        let Some(host) = self.host() else { return };
        let Some(button) = input::mouse_button(event.button) else {
            return;
        };
        let flags =
            input::with_pressed_button(input::modifiers(&event.modifiers), Some(event.button));
        let cef_event = input::mouse_event(event.position, self.shared.bounds(), flags);
        host.send_mouse_click_event(Some(&cef_event), button, 0, event.click_count as i32);
    }

    fn send_mouse_up(&self, event: &MouseUpEvent) {
        let Some(host) = self.host() else { return };
        let Some(button) = input::mouse_button(event.button) else {
            return;
        };
        let flags = input::modifiers(&event.modifiers);
        let cef_event = input::mouse_event(event.position, self.shared.bounds(), flags);
        host.send_mouse_click_event(Some(&cef_event), button, 1, event.click_count as i32);
    }

    fn send_scroll(&self, event: &ScrollWheelEvent) {
        // A windowed page takes its own scrolling from AppKit. A scroll only
        // gets here while its view is hidden, and Chromium stops the whole
        // app on a wheel event made up for a view that is not showing.
        if self.shared.is_windowed() {
            return;
        }
        let Some(host) = self.host() else { return };
        let flags = input::modifiers(&event.modifiers);
        let cef_event = input::mouse_event(event.position, self.shared.bounds(), flags);
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
            ScrollDelta::Lines(delta) => (delta.x * LINE_HEIGHT, delta.y * LINE_HEIGHT),
        };
        host.send_mouse_wheel_event(Some(&cef_event), dx.round() as i32, dy.round() as i32);
    }

    fn send_key_down(&mut self, event: &KeyDownEvent, _window: &Window, _cx: &mut Context<Self>) {
        let keystroke = event.keystroke.clone();
        input_trace(format_args!(
            "key down key={:?} char={:?} modifiers={:?}",
            keystroke.key, keystroke.key_char, keystroke.modifiers
        ));
        if self.keys_are_the_pages() {
            input_trace("the page has the keyboard: left to AppKit");
            return;
        }
        if input::should_wait_for_text_input(&keystroke) {
            input_trace("printable raw key held for AppKit text decision");
            self.pending_printable_key = Some(keystroke);
        } else if let Some(host) = self.host() {
            input_trace("non-printable raw key sent to CEF");
            host.send_key_event(Some(&input::key_down_event(&keystroke)));
        }
    }

    /// A windowed page that has the keyboard takes its keys from AppKit
    /// itself. gpui still hears some of them, because AppKit offers the
    /// arrows, Home, End, Page Up and Down, forward Delete and the function
    /// keys to the window as key equivalents before the page gets them, and
    /// gpui hands those to whatever it has in focus, which is this page.
    /// Sent on from here they would reach the page a second time, made up,
    /// with no editing command and a character that is not one: an arrow
    /// typed a blank instead of moving the caret.
    fn keys_are_the_pages(&self) -> bool {
        self.shared.is_windowed() && self.shared.page_has_keyboard()
    }

    fn send_key_up(&self, event: &KeyUpEvent) {
        input_trace(format_args!("key up key={:?}", event.keystroke.key));
        if self.keys_are_the_pages() {
            return;
        }
        let Some(host) = self.host() else { return };
        host.send_key_event(Some(&input::key_up_event(&event.keystroke)));
    }
}

/// How long a new page stays veiled at the longest (see `Shared::veil`):
/// should its first document never come in; once it is in, waiting for a
/// web page to say it has painted, so that a slow one is still seen loading;
/// and for a page with no script of ours in it to say so.
const VEIL_LONGEST: std::time::Duration = std::time::Duration::from_millis(1500);
pub(crate) const VEIL_FOR_PAINT: std::time::Duration = std::time::Duration::from_millis(700);
pub(crate) const VEIL_NO_SCRIPT: std::time::Duration = std::time::Duration::from_millis(50);

/// Chromium's zoom levels are powers of this: level 1 is 120%.
const ZOOM_STEP: f64 = 1.2;

impl Drop for Webview {
    fn drop(&mut self) {
        // Windows closing on the way out of a quit: CEF has gone already, and
        // touching or releasing anything of its now would crash. The pump
        // answered what was waiting before it shut CEF down.
        if pump::is_shut_down() {
            std::mem::forget(self.browser.take());
            std::mem::forget(self.shared.clone());
            std::mem::forget(self.media.clone());
            std::mem::forget(self.page.clone());
            return;
        }
        // A WebKit page has no browser of CEF's to close, and nothing later
        // that would take its view away: it goes here.
        if let Some(page) = self.shared.take_webkit() {
            if let Some(view) = self.shared.take_native_view() {
                view.dispose();
            }
            page.dispose();
            self.media.deny_all();
            self.page.cancel_all();
            return;
        }
        // A windowed page's view would otherwise stay on screen until CEF has
        // finished tearing the browser down.
        self.shared.hide_native_view_now();
        self.media.deny_all();
        self.page.cancel_all();
        if !self.shared.is_closing() {
            self.shared.set_closing();
            if let Some(host) = self.host() {
                host.close_browser(1);
            }
        }
    }
}

impl gpui::EventEmitter<crate::WebviewEvent> for Webview {}

impl Focusable for Webview {
    fn focus_handle(&self, _cx: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Webview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .key_context("Webview")
            .size_full()
            .overflow_hidden()
            // Off-screen, shows around a frame that has not caught up with a
            // resize yet. A windowed page needs none, and anything painted
            // under it shows through its anti-aliased rounded corners.
            .when(!self.shared.is_windowed(), |this| {
                this.bg(gpui::rgb(self.shared.backdrop()))
            })
            .rounded(self.corner_radius)
            .on_mouse_move(
                cx.listener(|this, event: &MouseMoveEvent, _, _| this.send_mouse_move(event)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    // Focusing raises on_focus_in, which is what tells CEF.
                    window.focus(&this.focus_handle, cx);
                    this.send_mouse_down(event);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, _| this.send_mouse_down(event)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, _| this.send_mouse_up(event)),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, _, _| this.send_mouse_up(event)),
            )
            .on_scroll_wheel(
                cx.listener(|this, event: &ScrollWheelEvent, _, _| this.send_scroll(event)),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.send_key_down(event, window, cx)
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| this.send_key_up(event)))
            .child(WebviewSurface {
                shared: self.shared.clone(),
                webview: cx.entity(),
                focus_handle: self.focus_handle.clone(),
                corner_radius: self.corner_radius,
            })
    }
}

/// Draws the most recent frame and writes the laid-out rect back to [`Shared`].
///
/// The rect is needed for two things:
/// - answering CEF's `get_view_rect`, i.e. what size it should render at
/// - translating window-space mouse positions into view space
struct WebviewSurface {
    shared: Rc<Shared>,
    webview: gpui::Entity<Webview>,
    focus_handle: gpui::FocusHandle,
    corner_radius: Pixels,
}

impl WebviewSurface {
    /// The page layer. Once CEF has caught up with the laid-out size it fills
    /// the view exactly. Mid-resize, the last frame is still the old size: it
    /// is drawn at that size, pinned top-left, the way Chrome does it, rather
    /// than stretched, which warps the page on every frame of a resize. The
    /// webview's background, sampled from the page, fills any gap.
    fn page_element(&self, frame: &Frame) -> AnyElement {
        let scale = self.shared.scale_factor().max(1.);
        let (pixel_width, pixel_height) = match frame {
            Frame::Accelerated(buffer) => (buffer.get_width() as f32, buffer.get_height() as f32),
            Frame::Cpu(image) => {
                let size = image.size(0);
                (size.width.0 as f32, size.height.0 as f32)
            }
        };
        let width = px(pixel_width / scale);
        let height = px(pixel_height / scale);
        let view = self.shared.view_size();
        let fits = (f32::from(width) - f32::from(view.width)).abs() < 1.
            && (f32::from(height) - f32::from(view.height)).abs() < 1.;
        if fits {
            return frame_element(frame, self.corner_radius);
        }
        // Only the top-left corner is sure to line up with the view's corner.
        let radius = self.corner_radius;
        match frame {
            Frame::Accelerated(buffer) => surface(buffer.clone())
                .object_fit(ObjectFit::Fill)
                .w(width)
                .h(height)
                .flex_shrink_0()
                .rounded_tl(radius)
                .into_any_element(),
            Frame::Cpu(image) => gpui::img(ImageSource::Render(image.clone()))
                .object_fit(ObjectFit::Fill)
                .w(width)
                .h(height)
                .flex_shrink_0()
                .rounded_tl(radius)
                .into_any_element(),
        }
    }

    fn build_child(&self) -> Option<AnyElement> {
        let page = self
            .shared
            .with_frame(|frame| frame.map(|frame| self.page_element(frame)))?;

        // CEF paints `<select>` dropdowns and similar into a separate layer with
        // its own rect, so they have to be composited over the page here.
        let popup = self.shared.with_popup(|popup| {
            popup.map(|(frame, rect)| {
                div()
                    .absolute()
                    .left(rect.origin.x)
                    .top(rect.origin.y)
                    .w(rect.size.width)
                    .h(rect.size.height)
                    .child(frame_element(frame, px(0.)))
                    .into_any_element()
            })
        });

        Some(match popup {
            Some(popup) => div()
                .relative()
                .size_full()
                .child(page)
                .child(popup)
                .into_any_element(),
            None => page,
        })
    }
}

/// Draws one CEF layer, whichever way its frame arrived.
fn frame_element(frame: &Frame, corner_radius: Pixels) -> AnyElement {
    match frame {
        Frame::Accelerated(buffer) => surface(buffer.clone())
            .object_fit(ObjectFit::Fill)
            .size_full()
            .rounded(corner_radius)
            .into_any_element(),
        Frame::Cpu(image) => gpui::img(ImageSource::Render(image.clone()))
            .object_fit(ObjectFit::Fill)
            .size_full()
            .rounded(corner_radius)
            .into_any_element(),
    }
}

impl Element for WebviewSurface {
    type RequestLayoutState = Option<AnyElement>;
    /// The hitbox the page's cursor choice is attached to.
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();

        let mut child = self.build_child();
        let layout_id = match child.as_mut() {
            Some(child) => {
                let child_id = child.request_layout(window, cx);
                window.request_layout(style, [child_id], cx)
            }
            None => window.request_layout(style, [], cx),
        };
        (layout_id, child)
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.shared.set_window(window.window_handle());
        self.shared
            .set_layout(bounds, window.scale_factor(), native::parent_view(window));
        if let Some(child) = child.as_mut() {
            child.prepaint(window, cx);
        }
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = child.as_mut() {
            child.paint(window, cx);
        }
        if log::log_enabled!(target: "perf", log::Level::Debug) {
            let drawn = self.shared.with_frame(|frame| match frame {
                Some(Frame::Accelerated(buffer)) => (buffer.get_width(), buffer.get_height()),
                Some(Frame::Cpu(image)) => {
                    let size = image.size(0);
                    (size.width.0 as usize, size.height.0 as usize)
                }
                None => (0, 0),
            });
            log::debug!(target: "perf", "drawn {}x{}", drawn.0, drawn.1);
        }
        // The page's cursor is applied here, in both modes. Off-screen, CEF
        // never sets a real cursor. Windowed, it could, but gpui re-applies
        // the cursor of whatever is under the mouse on every redraw, falling
        // back to an arrow, so a cursor Chromium set would not last; CEF is
        // told the cursor is handled (`on_cursor_change`) and gpui shows it.
        window.set_cursor_style(self.shared.cursor(), hitbox);

        // A windowed page takes text input natively.
        if self.shared.is_windowed() {
            return;
        }

        // Registers the page as the window's text input target, which is what
        // lets the OS input method compose into it. See [`ime`].
        window.handle_input(
            &self.focus_handle,
            gpui::ElementInputHandler::new(bounds, self.webview.clone()),
            cx,
        );
    }
}

impl IntoElement for WebviewSurface {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// A [`crate::CookieSpec`] in CEF's shape. CEF counts time in microseconds
/// from 1601-01-01.
fn cef_cookie(spec: &crate::CookieSpec) -> cef::Cookie {
    const EPOCH_GAP_SECONDS: i64 = 11_644_473_600;
    let expires = spec.expires.map(|unix| cef::Basetime {
        val: (unix + EPOCH_GAP_SECONDS) * 1_000_000,
    });
    cef::Cookie {
        name: spec.name.as_str().into(),
        value: spec.value.as_str().into(),
        domain: spec.domain.as_str().into(),
        path: spec.path.as_str().into(),
        secure: spec.secure.into(),
        httponly: spec.http_only.into(),
        has_expires: expires.is_some().into(),
        expires: expires.unwrap_or_default(),
        same_site: match spec.same_site {
            crate::SameSite::Unspecified => cef::CookieSameSite::UNSPECIFIED,
            crate::SameSite::None => cef::CookieSameSite::NO_RESTRICTION,
            crate::SameSite::Lax => cef::CookieSameSite::LAX_MODE,
            crate::SameSite::Strict => cef::CookieSameSite::STRICT_MODE,
        },
        ..Default::default()
    }
}

/// Where CEF's loader will look for the framework binary, if it is there:
/// `Contents/Frameworks` beside the executable's `Contents/MacOS`.
fn framework_binary(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let binary = exe
        .parent()?
        .join("../Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework");
    binary.exists().then_some(binary)
}

#[cfg(test)]
mod tests {
    use super::framework_binary;

    #[test]
    fn the_framework_is_found_only_where_the_bundle_keeps_it() {
        let root = std::env::temp_dir().join(format!("gpui-cef-framework-{}", std::process::id()));
        let exe = root.join("Demo.app/Contents/MacOS/demo");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(
            framework_binary(&exe),
            None,
            "a bare executable has no framework"
        );

        let binary = root.join(
            "Demo.app/Contents/Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework",
        );
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"").unwrap();
        assert_eq!(
            framework_binary(&exe).map(|path| path.canonicalize().unwrap()),
            Some(binary.canonicalize().unwrap())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
