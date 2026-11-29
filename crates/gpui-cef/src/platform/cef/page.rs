//! What a page asks of the application beyond its pixels: dialogs, sign-ins,
//! right-click menus, downloads, links that want a tab of their own, and word
//! of it hanging or crashing.
//!
//! Alloy-style browsers have no UI for any of this. Some of it CEF drops
//! silently (an HTTP sign-in, say) and some it shows in a bare window of its
//! own (an `alert()`). Everything comes through here instead, for the
//! application to show in its own chrome. Requests the user has to answer are
//! queued as in [`super::media`]; CEF holds the page until then.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Mutex,
};

// The wrap_* macros name CEF's traits unqualified, as in `handlers`.
use cef::{rc::Rc as _, *};

use super::shared::Shared;
use crate::{
    ClientCertificate, ContextMenuBuilder, ContextTarget, CrashKind, DialogKind, Disposition,
    DownloadAction, DownloadState, DownloadUpdate, FindResult, MediaKind, MenuEntry, NativeCommand,
    PageAnswer, PageRequest, PageSecurity, RuntimeEvent, SiteCertificate, WebviewEvent,
    MAX_MENU_COMMAND,
};

/// The first id CEF leaves to applications (`MENU_ID_USER_FIRST`).
const MENU_USER_FIRST: i32 = 26500;

/// Seconds between the Windows epoch, which CEF counts from, and the Unix one.
const WINDOWS_TO_UNIX_EPOCH: i64 = 11_644_473_600;

fn text(value: &CefStringUserfree) -> String {
    CefStringUtf16::from(value).to_string()
}

/// The address that says whose a frame is: its own, or for a blank frame,
/// which has its creator's origin, the nearest frame above it with one.
/// See [`crate::WebviewEvent::ExternalUrl`].
pub(crate) fn frame_url(frame: Option<&cef::Frame>) -> String {
    let Some(mut frame) = frame.cloned() else {
        return String::new();
    };
    // Frames nest only so deep; this only guards against a loop.
    for _ in 0..64 {
        let url = text(&frame.url());
        if !crate::page::inherits_origin(&url) {
            return url;
        }
        match frame.parent() {
            Some(parent) => frame = parent,
            None => return url,
        }
    }
    String::new()
}

fn string(value: Option<&CefString>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

/// How a queued request is answered.
enum Answer {
    Dialog(JsdialogCallback),
    Certificates {
        callback: SelectClientCertificateCallback,
        certificates: Vec<Option<X509Certificate>>,
    },
    Auth(AuthCallback),
    Unresponsive(UnresponsiveProcessCallback),
}

struct Pending {
    request: PageRequest,
    answer: Answer,
}

/// A sign-in on its way from CEF's IO thread to the main one. CEF's objects
/// are safe to pass between threads; the wrappers just do not say so.
struct AuthAsk {
    browser: i32,
    request: (String, String, bool),
    callback: AuthCallback,
}

// SAFETY: CEF's callbacks are reference counted atomically and may be used
// from any thread.
unsafe impl Send for AuthAsk {}

/// Sign-ins waiting for the pump, the one request that arrives off the main
/// thread.
static AUTH_ASKS: Mutex<Vec<AuthAsk>> = Mutex::new(Vec::new());

thread_local! {
    /// Each download's controls, once CEF has handed them over.
    static DOWNLOADS: RefCell<HashMap<u32, DownloadItemCallback>> = RefCell::new(HashMap::new());
    /// Where unfinished downloads were sent. Nothing is on disk at first, so
    /// the disk cannot say a name is taken.
    static DESTINATIONS: RefCell<HashMap<u32, PathBuf>> = RefCell::new(HashMap::new());
}

/// The sign-ins on their way here for `browser`.
fn auth_asks_of(browser: i32) -> Vec<AuthAsk> {
    let mut asks = AUTH_ASKS.lock().unwrap_or_else(|error| error.into_inner());
    let (mine, others) = std::mem::take(&mut *asks)
        .into_iter()
        .partition(|ask: &AuthAsk| ask.browser == browser);
    *asks = others;
    mine
}

/// Does `action` to a download.
pub(crate) fn control_download(id: u32, action: DownloadAction) {
    DOWNLOADS.with(|downloads| {
        if let Some(callback) = downloads.borrow().get(&id) {
            match action {
                DownloadAction::Pause => callback.pause(),
                DownloadAction::Resume => callback.resume(),
                DownloadAction::Cancel => callback.cancel(),
            }
        }
    });
}

/// One webview's requests and everything else the page has going on.
pub(crate) struct PageState {
    shared: Rc<Shared>,
    pending: RefCell<Vec<Pending>>,
    next_id: Cell<u64>,
    context_menu: Option<ContextMenuBuilder>,
    /// What the menu on screen was opened on.
    context_target: RefCell<Option<ContextTarget>>,
    find: Cell<FindResult>,
    download_dir: PathBuf,
    /// Whether the page lives in an ephemeral request context.
    private: bool,
    /// Whether anything shows [`PageRequest`]s for this page. For one that
    /// has nothing to show them in, they stay with CEF: taken here, a dialog
    /// would hold the page forever. Read from CEF's IO thread too, which is
    /// fine as it never changes.
    answers_requests: bool,
    /// Where the download of this address goes, once it starts.
    save_as: RefCell<Option<(String, PathBuf)>>,
    /// Where the main frame is headed, which the tab's address only says
    /// once it has arrived.
    navigating: RefCell<String>,
    /// Where the main frame may go while it is held in place: see
    /// [`crate::Webview::hold_in_place`].
    held_to: RefCell<Option<String>>,
    /// The password manager's offer to save a sign-in made here.
    pub(crate) passwords: super::passwords::PasswordState,
}

impl PageState {
    pub(crate) fn new(
        shared: Rc<Shared>,
        context_menu: Option<ContextMenuBuilder>,
        download_dir: PathBuf,
        private: bool,
        answers_requests: bool,
    ) -> Rc<Self> {
        Rc::new(Self {
            shared,
            pending: RefCell::new(Vec::new()),
            next_id: Cell::new(1),
            context_menu,
            context_target: RefCell::new(None),
            find: Cell::new(FindResult::default()),
            download_dir,
            private,
            answers_requests,
            save_as: RefCell::new(None),
            navigating: RefCell::new(String::new()),
            held_to: RefCell::new(None),
            passwords: Default::default(),
        })
    }

    pub(crate) fn requests(&self) -> Vec<PageRequest> {
        self.pending
            .borrow()
            .iter()
            .map(|pending| pending.request.clone())
            .collect()
    }

    pub(crate) fn find_result(&self) -> FindResult {
        self.find.get()
    }

    pub(crate) fn clear_find_result(&self) {
        self.find.set(FindResult::default());
    }

    /// See [`crate::Webview::hold_in_place`].
    pub(crate) fn hold_to(&self, prefix: Option<String>) {
        *self.held_to.borrow_mut() = prefix;
    }

    /// Whether the main frame may go to `url` as it is held: only to the
    /// page it is held to, give or take a fragment, and not to the one showing,
    /// which is a reload, unless what shows is broken: a failed load or a
    /// crash is tried again. Going back or forward goes elsewhere, so is
    /// held back too, whoever asks: the page's menu, an extension, Chromium.
    fn may_go_to(&self, url: &str) -> bool {
        let held = self.held_to.borrow().clone();
        let showing = self.shared.url();
        let may = may_go(held.as_deref(), &showing, self.shared.is_broken(), url);
        if may && held.is_some() && showing == url {
            // Tried again; it says if it fails again.
            self.shared.set_broken(false);
        }
        may
    }

    /// Sends the next download of `url` to `path`.
    pub(crate) fn save_next_download(&self, url: &str, path: &Path) {
        *self.save_as.borrow_mut() = Some((url.to_string(), path.to_path_buf()));
    }

    /// Where a download of `url` was asked to go, if it was.
    fn take_save_path(&self, url: &str) -> Option<PathBuf> {
        let mut save_as = self.save_as.borrow_mut();
        let matches = save_as.as_ref().is_some_and(|(wanted, _)| wanted == url);
        matches
            .then(|| save_as.take())
            .flatten()
            .map(|(_, path)| path)
    }

    fn next_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    fn queue(&self, request: PageRequest, answer: Answer) {
        self.pending.borrow_mut().push(Pending { request, answer });
        self.shared.mark_dirty();
    }

    /// Drops requests matching `is_gone`, which CEF no longer wants answered.
    fn withdraw(&self, is_gone: impl Fn(&Answer) -> bool) {
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *self.pending.borrow_mut())
            .into_iter()
            .partition(|item| is_gone(&item.answer));
        *self.pending.borrow_mut() = kept;
        if !gone.is_empty() {
            self.shared.mark_dirty();
        }
        // Outside the borrow: the last reference to a dialog's callback going
        // makes CEF reset the dialog state, which comes straight back here.
        drop(gone);
    }

    /// Answers request `id`. Unknown ids (already answered, or withdrawn by
    /// CEF) are ignored.
    pub(crate) fn answer(&self, id: u64, answer: PageAnswer) {
        let pending = {
            let mut queue = self.pending.borrow_mut();
            let Some(index) = queue.iter().position(|item| item.request.id() == id) else {
                return;
            };
            queue.remove(index)
        };
        // Outside the borrow: CEF may call straight back into this handler.
        match pending.answer {
            Answer::Dialog(callback) => match answer {
                PageAnswer::Accept { text } => callback.cont(1, Some(&text.as_str().into())),
                _ => callback.cont(0, None),
            },
            Answer::Auth(callback) => match answer {
                PageAnswer::Credentials { username, password } => callback.cont(
                    Some(&username.as_str().into()),
                    Some(&password.as_str().into()),
                ),
                _ => callback.cancel(),
            },
            Answer::Certificates {
                callback,
                certificates,
            } => {
                let chosen = match answer {
                    PageAnswer::Certificate(index) => certificates.into_iter().nth(index).flatten(),
                    _ => None,
                };
                let mut chosen = chosen;
                callback.select(chosen.as_mut());
            }
            Answer::Unresponsive(callback) => match answer {
                PageAnswer::EndProcess => callback.terminate(),
                _ => callback.wait(),
            },
        }
        self.shared.mark_dirty();
    }

    /// Turns everything down, for a closing webview: an unanswered callback
    /// leaves the page waiting forever.
    pub(crate) fn cancel_all(&self) {
        // Those still on their way too: nothing picks them up after this.
        for ask in auth_asks_of(self.shared.browser_id()) {
            ask.callback.cancel();
        }
        self.cancel_matching(|_| true);
    }

    /// Turns down sign-ins and certificate requests, whose network request
    /// has been left behind. They do not end by themselves, as dialogs do.
    /// One still on its way here stays: Chromium asks for a page's login just
    /// after committing the empty page that stands in for it.
    pub(crate) fn cancel_sign_ins(&self) {
        self.cancel_matching(|answer| {
            matches!(answer, Answer::Auth(_) | Answer::Certificates { .. })
        });
    }

    fn cancel_matching(&self, matching: impl Fn(&Answer) -> bool) {
        let ids: Vec<u64> = self
            .pending
            .borrow()
            .iter()
            .filter(|item| matching(&item.answer))
            .map(|item| item.request.id())
            .collect();
        for id in ids {
            self.answer(id, PageAnswer::Cancel);
        }
    }

    /// Queues a sign-in that came in from the IO thread.
    pub(crate) fn take_auth_asks(&self, browser: i32) {
        for ask in auth_asks_of(browser) {
            let (host, realm, is_proxy) = ask.request;
            // Says that it happened and not where: the log names no site.
            log::info!("a page asks for a name and password");
            let id = self.next_id();
            let for_page = crate::is_at_host(&self.shared.url(), &host)
                || crate::is_at_host(&self.navigating.borrow(), &host);
            self.queue(
                PageRequest::Auth {
                    id,
                    host,
                    realm,
                    is_proxy,
                    for_page,
                },
                Answer::Auth(ask.callback),
            );
        }
    }
}

fn disposition(value: WindowOpenDisposition) -> Option<Disposition> {
    match value {
        WindowOpenDisposition::NEW_FOREGROUND_TAB | WindowOpenDisposition::SINGLETON_TAB => {
            Some(Disposition::ForegroundTab)
        }
        WindowOpenDisposition::NEW_BACKGROUND_TAB => Some(Disposition::BackgroundTab),
        WindowOpenDisposition::NEW_WINDOW => Some(Disposition::NewWindow),
        WindowOpenDisposition::NEW_POPUP => Some(Disposition::Popup),
        _ => None,
    }
}

/// How a popup asked to open, as far as the application cares.
pub(crate) fn popup_disposition(value: WindowOpenDisposition) -> Disposition {
    disposition(value).unwrap_or(Disposition::ForegroundTab)
}

fn crash_kind(status: TerminationStatus) -> CrashKind {
    match status {
        TerminationStatus::PROCESS_WAS_KILLED => CrashKind::Killed,
        TerminationStatus::PROCESS_OOM => CrashKind::OutOfMemory,
        TerminationStatus::LAUNCH_FAILED => CrashKind::LaunchFailed,
        _ => CrashKind::Crashed,
    }
}

wrap_request_handler! {
    pub(crate) struct GpuiCefRequestHandler {
        page: Rc<PageState>,
    }

    impl RequestHandler {
        /// Addresses for other apps never reach Chromium, which would only
        /// show an error page for them. On the main thread, unlike
        /// `on_protocol_execution`, and it says whether anyone clicked.
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            request: Option<&mut Request>,
            user_gesture: ::std::os::raw::c_int,
            _is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(url) = request.map(|request| text(&request.url())) else {
                return 0;
            };
            if frame.as_ref().is_some_and(|frame| frame.is_main() != 0) {
                if !self.page.may_go_to(&url) {
                    log::debug!("held in place: not going to {url}");
                    return 1;
                }
                self.page.navigating.replace(url.clone());
            }
            if crate::is_browser_url(&url) {
                return 0;
            }
            self.page.shared.push_event(WebviewEvent::ExternalUrl {
                url,
                frame_url: frame_url(frame.as_deref()),
                user_gesture: user_gesture != 0,
                main_frame: frame.is_none_or(|frame| frame.is_main() != 0),
            });
            1
        }

        /// A Cmd-click or a middle click. Left alone, CEF navigates the tab
        /// the click was in. A script can fake the modifier keys but not the
        /// click, so without one nothing opens.
        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let (Some(url), Some(disposition)) =
                (target_url.map(|url| url.to_string()), disposition(target_disposition))
            else {
                return 0;
            };
            let event = if user_gesture == 0 {
                WebviewEvent::PopupBlocked(url)
            } else if !crate::is_browser_url(&url) {
                // In the name of the frame the link is in, as in
                // `on_before_popup`.
                WebviewEvent::ExternalUrl {
                    url,
                    frame_url: frame_url(frame.as_deref()),
                    user_gesture: true,
                    main_frame: frame.is_some_and(|frame| frame.is_main() != 0),
                }
            } else {
                WebviewEvent::OpenUrl { url, disposition }
            };
            self.page.shared.push_event(event);
            1
        }

        /// Runs on CEF's IO thread, where nothing of the webview's can be
        /// touched. The pump picks the sign-in up from here (see
        /// `PageState::take_auth_asks`).
        fn auth_credentials(
            &self,
            browser: Option<&mut Browser>,
            _origin_url: Option<&CefString>,
            is_proxy: ::std::os::raw::c_int,
            host: Option<&CefString>,
            _port: ::std::os::raw::c_int,
            realm: Option<&CefString>,
            _scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> ::std::os::raw::c_int {
            if !self.page.answers_requests {
                return 0;
            }
            let (Some(browser), Some(callback)) = (browser, callback) else {
                return 0;
            };
            AUTH_ASKS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(AuthAsk {
                    browser: browser.identifier(),
                    request: (string(host), string(realm), is_proxy != 0),
                    callback: callback.clone(),
                });
            super::pump::schedule(0.);
            1
        }

        fn on_select_client_certificate(
            &self,
            _browser: Option<&mut Browser>,
            _is_proxy: ::std::os::raw::c_int,
            host: Option<&CefString>,
            _port: ::std::os::raw::c_int,
            certificates: Option<&[Option<X509Certificate>]>,
            callback: Option<&mut SelectClientCertificateCallback>,
        ) -> ::std::os::raw::c_int {
            if !self.page.answers_requests {
                return 0;
            }
            let (Some(certificates), Some(callback)) = (certificates, callback) else {
                return 0;
            };
            if certificates.is_empty() {
                return 0;
            }
            let named = |principal: Option<X509CertPrincipal>| {
                principal.map(|name| text(&name.display_name())).unwrap_or_default()
            };
            let shown = certificates
                .iter()
                .flatten()
                .map(|certificate| ClientCertificate {
                    subject: named(certificate.subject()),
                    issuer: named(certificate.issuer()),
                })
                .collect();
            let id = self.page.next_id();
            self.page.queue(
                PageRequest::ClientCertificate {
                    id,
                    host: string(host),
                    certificates: shown,
                },
                Answer::Certificates {
                    callback: callback.clone(),
                    // In the order shown: the answer is a place in that list.
                    certificates: certificates.iter().filter(|c| c.is_some()).cloned().collect(),
                },
            );
            1
        }

        fn on_render_process_unresponsive(
            &self,
            _browser: Option<&mut Browser>,
            callback: Option<&mut UnresponsiveProcessCallback>,
        ) -> ::std::os::raw::c_int {
            if !self.page.answers_requests {
                return 0;
            }
            let Some(callback) = callback else { return 0 };
            // Chromium asks again if it stays stuck; one question is enough.
            let asked = self
                .page
                .pending
                .borrow()
                .iter()
                .any(|item| matches!(item.answer, Answer::Unresponsive(_)));
            if !asked {
                let id = self.page.next_id();
                self.page.queue(
                    PageRequest::Unresponsive { id },
                    Answer::Unresponsive(callback.clone()),
                );
            }
            1
        }

        fn on_render_process_responsive(&self, _browser: Option<&mut Browser>) {
            self.page
                .withdraw(|answer| matches!(answer, Answer::Unresponsive(_)));
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            status: TerminationStatus,
            _error_code: ::std::os::raw::c_int,
            _error_string: Option<&CefString>,
        ) {
            log::warn!("a page's process ended: {status:?}");
            self.page.shared.set_broken(true);
            self.page.withdraw(|answer| {
                matches!(answer, Answer::Unresponsive(_) | Answer::Dialog(_))
            });
            self.page
                .shared
                .push_event(WebviewEvent::Crashed(crash_kind(status)));
        }
    }
}

wrap_jsdialog_handler! {
    pub(crate) struct GpuiCefDialogHandler {
        page: Rc<PageState>,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message_text: Option<&CefString>,
            default_prompt_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            _suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if !self.page.answers_requests {
                return 0;
            }
            let Some(callback) = callback else { return 0 };
            let kind = match dialog_type {
                JsdialogType::CONFIRM => DialogKind::Confirm,
                JsdialogType::PROMPT => DialogKind::Prompt {
                    default_text: string(default_prompt_text),
                },
                _ => DialogKind::Alert,
            };
            let id = self.page.next_id();
            self.page.queue(
                PageRequest::Dialog {
                    id,
                    kind,
                    origin: string(origin_url),
                    message: string(message_text),
                },
                Answer::Dialog(callback.clone()),
            );
            1
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            message_text: Option<&CefString>,
            is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            if !self.page.answers_requests {
                return 0;
            }
            let Some(callback) = callback else { return 0 };
            let id = self.page.next_id();
            self.page.queue(
                PageRequest::Dialog {
                    id,
                    kind: DialogKind::BeforeUnload {
                        is_reload: is_reload != 0,
                    },
                    origin: self.page.shared.url(),
                    message: string(message_text),
                },
                Answer::Dialog(callback.clone()),
            );
            1
        }

        /// The page moved on, and its dialogs with it.
        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            self.page.withdraw(|answer| matches!(answer, Answer::Dialog(_)));
        }
    }
}

fn add_entries(model: &mut MenuModel, entries: &[MenuEntry], first_free: &mut i32) {
    for entry in entries {
        match entry {
            MenuEntry::Separator => {
                model.add_separator();
            }
            MenuEntry::Item {
                command,
                label,
                enabled,
            } if *command < MAX_MENU_COMMAND => {
                let id = MENU_USER_FIRST + *command as i32;
                model.add_item(id, Some(&label.as_str().into()));
                if !enabled {
                    model.set_enabled(id, 0);
                }
            }
            MenuEntry::Item { .. } => log::warn!("a menu command is out of range"),
            MenuEntry::Native(command) => {
                let (id, label) = native_command(*command);
                model.add_item(id, Some(&label.into()));
            }
            MenuEntry::Submenu { label, items } => {
                // Above every command, and CEF wants an id even for these.
                *first_free -= 1;
                if let Some(mut submenu) =
                    model.add_sub_menu(*first_free, Some(&label.as_str().into()))
                {
                    add_entries(&mut submenu, items, first_free);
                }
            }
        }
    }
}

// CEF's `cef_menu_id_t`.
const MENU_BACK: i32 = 100;
const MENU_FORWARD: i32 = 101;
const MENU_UNDO: i32 = 110;
const MENU_REDO: i32 = 111;
const MENU_CUT: i32 = 112;
const MENU_COPY: i32 = 113;
const MENU_PASTE: i32 = 114;
const MENU_SELECT_ALL: i32 = 117;

/// The id of a command, and what to call it.
fn native_command(command: NativeCommand) -> (i32, &'static str) {
    match command {
        NativeCommand::Back => (MENU_BACK, "Back"),
        NativeCommand::Forward => (MENU_FORWARD, "Forward"),
        NativeCommand::Reload => (102, "Reload"),
        NativeCommand::Undo => (MENU_UNDO, "Undo"),
        NativeCommand::Redo => (MENU_REDO, "Redo"),
        NativeCommand::Cut => (MENU_CUT, "Cut"),
        NativeCommand::Copy => (MENU_COPY, "Copy"),
        NativeCommand::Paste => (MENU_PASTE, "Paste"),
        NativeCommand::SelectAll => (MENU_SELECT_ALL, "Select All"),
        NativeCommand::ViewSource => (132, "View Page Source"),
    }
}

/// Greys out what can't be done just now. CEF only does this for the menu it
/// builds itself, and that one is cleared to make way for the application's.
fn disable_impossible(model: &mut MenuModel, browser: &Browser, params: &ContextMenuParams) {
    let can_edit = params.edit_state_flags().as_ref().0;
    // cef_context_menu_edit_state_flags_t.
    let edits = [
        (MENU_UNDO, 1),
        (MENU_REDO, 2),
        (MENU_CUT, 4),
        (MENU_COPY, 8),
        (MENU_PASTE, 16),
        (MENU_SELECT_ALL, 64),
    ];
    for (id, flag) in edits {
        model.set_enabled(id, (can_edit & flag != 0) as _);
    }
    model.set_enabled(MENU_BACK, browser.can_go_back());
    model.set_enabled(MENU_FORWARD, browser.can_go_forward());
}

fn context_target(params: &ContextMenuParams) -> ContextTarget {
    let mut suggestions = CefStringList::new();
    params.dictionary_suggestions(Some(&mut suggestions));
    ContextTarget {
        page_url: text(&params.page_url()),
        link_url: text(&params.link_url()),
        media_url: text(&params.source_url()),
        media: match params.media_type() {
            ContextMenuMediaType::IMAGE => MediaKind::Image,
            ContextMenuMediaType::VIDEO => MediaKind::Video,
            ContextMenuMediaType::AUDIO => MediaKind::Audio,
            _ => MediaKind::None,
        },
        selection: text(&params.selection_text()),
        is_editable: params.is_editable() != 0,
        misspelled_word: text(&params.misspelled_word()),
        suggestions: super::handlers::strings(&suggestions),
        x: params.xcoord(),
        y: params.ycoord(),
    }
}

/// What the browser knows of how `entry` was fetched.
pub(crate) fn page_security(entry: &NavigationEntry) -> PageSecurity {
    let Some(status) = entry.sslstatus() else {
        return PageSecurity::default();
    };
    let named = |principal: Option<X509CertPrincipal>| {
        principal
            .map(|name| text(&name.display_name()))
            .unwrap_or_default()
    };
    let certificate = status.x509_certificate().map(|certificate| {
        let expiry = certificate.valid_expiry().val;
        SiteCertificate {
            subject: named(certificate.subject()),
            issuer: named(certificate.issuer()),
            expires: (expiry != 0).then(|| expiry / 1_000_000 - WINDOWS_TO_UNIX_EPOCH),
        }
    });
    PageSecurity {
        encrypted: status.is_secure_connection() != 0,
        certificate_errors: is_cert_status_error(status.cert_status()) != 0,
        insecure_content: status.content_status().get_raw() != 0,
        certificate,
    }
}

wrap_context_menu_handler! {
    pub(crate) struct GpuiCefContextMenuHandler {
        page: Rc<PageState>,
    }

    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut cef::Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            let (Some(browser), Some(params), Some(model), Some(build)) =
                (browser, params, model, self.page.context_menu)
            else {
                return;
            };
            let target = context_target(params);
            // The application's, called from inside CEF, where a panic
            // cannot unwind. Without its menu, the page gets Chromium's.
            let Some(entries) = crate::panics::guard("the context menu", || build(&target)) else {
                return;
            };
            *self.page.context_target.borrow_mut() = Some(target);
            model.clear();
            // Submenus count down from the top of the range CEF leaves us.
            let mut first_free = MENU_USER_FIRST + MAX_MENU_COMMAND as i32;
            add_entries(model, &entries, &mut first_free);
            disable_impossible(model, browser, params);
        }

        fn on_context_menu_command(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut cef::Frame>,
            _params: Option<&mut ContextMenuParams>,
            command_id: ::std::os::raw::c_int,
            _event_flags: EventFlags,
        ) -> ::std::os::raw::c_int {
            if command_id < MENU_USER_FIRST {
                return 0;
            }
            let target = self.page.context_target.borrow_mut().take().unwrap_or_default();
            self.page.shared.push_event(WebviewEvent::ContextCommand {
                command: (command_id - MENU_USER_FIRST) as u32,
                target,
            });
            1
        }
    }
}

wrap_download_handler! {
    pub(crate) struct GpuiCefDownloadHandler {
        page: Rc<PageState>,
    }

    impl DownloadHandler {
        /// cef-rs fills in every method of a handler, and what it fills in
        /// here says no, where CEF's own default says yes: left out, every
        /// download from a link is silently cancelled.
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            1
        }

        /// Straight into the downloads folder, as in every browser nowadays:
        /// asking where would need a panel for each file.
        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else { return 0 };
            let Some(item) = download_item else { return 0 };
            let id = item.id();
            let path = self
                .page
                .take_save_path(&text(&item.original_url()))
                .unwrap_or_else(|| {
                    let reserved = DESTINATIONS
                        .with(|paths| paths.borrow().values().cloned().collect::<Vec<_>>());
                    crate::unique_download_path(
                        &self.page.download_dir,
                        &string(suggested_name),
                        &reserved,
                    )
                });
            DESTINATIONS.with(|paths| paths.borrow_mut().insert(id, path.clone()));
            let path = path.to_string_lossy();
            log::info!("download {id} starting");
            log::debug!("download {id} goes to {path}");
            callback.cont(Some(&path.as_ref().into()), 0);
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let id = item.id();
            log::debug!(
                "download {id}: {} of {} to {}",
                item.received_bytes(),
                item.total_bytes(),
                text(&item.full_path())
            );
            let state = if item.is_complete() != 0 {
                DownloadState::Complete
            } else if item.is_canceled() != 0 {
                DownloadState::Cancelled
            } else if item.is_interrupted() != 0 {
                DownloadState::Failed
            } else if item.is_paused() != 0 {
                DownloadState::Paused
            } else {
                DownloadState::InProgress
            };
            if state == DownloadState::Failed {
                log::warn!("download {id} failed: {:?}", item.interrupt_reason());
            }
            if state == DownloadState::Complete {
                ensure_quarantined(Path::new(&text(&item.full_path())));
            }
            DOWNLOADS.with(|downloads| {
                let mut downloads = downloads.borrow_mut();
                match (state, callback) {
                    (DownloadState::InProgress | DownloadState::Paused, Some(callback)) => {
                        downloads.insert(id, callback.clone());
                    }
                    _ => {
                        downloads.remove(&id);
                        DESTINATIONS.with(|paths| paths.borrow_mut().remove(&id));
                    }
                }
            });
            super::pump::post(RuntimeEvent::Download(DownloadUpdate {
                id,
                url: text(&item.url()),
                path: text(&item.full_path()).into(),
                received_bytes: item.received_bytes().max(0) as u64,
                total_bytes: item.total_bytes().max(0) as u64,
                bytes_per_second: item.current_speed().max(0) as u64,
                state,
                private: self.page.private,
            }));
        }
    }
}

wrap_find_handler! {
    pub(crate) struct GpuiCefFindHandler {
        page: Rc<PageState>,
    }

    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Browser>,
            _identifier: ::std::os::raw::c_int,
            count: ::std::os::raw::c_int,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: ::std::os::raw::c_int,
            final_update: ::std::os::raw::c_int,
        ) {
            self.page.find.set(FindResult {
                count: count.max(0) as u32,
                active: active_match_ordinal.max(0) as u32,
                finished: final_update != 0,
            });
            self.page.shared.mark_dirty();
        }
    }
}

wrap_pdf_print_callback! {
    pub(crate) struct GpuiCefPdfCallback {
        shared: Rc<Shared>,
    }

    impl PdfPrintCallback {
        fn on_pdf_print_finished(
            &self,
            path: Option<&CefString>,
            ok: ::std::os::raw::c_int,
        ) {
            self.shared.push_event(WebviewEvent::PdfSaved {
                path: string(path).into(),
                ok: ok != 0,
            });
        }
    }
}

/// Gives a finished download the quarantine flag if it has none, so macOS
/// checks it with Gatekeeper the first time it is opened. Chromium's own
/// download code is expected to set it, with more detail, and that one is
/// left alone: this only covers a file that arrived without any.
fn ensure_quarantined(path: &Path) {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let (Ok(file), Ok(name)) = (
        CString::new(path.as_os_str().as_bytes()),
        CString::new("com.apple.quarantine"),
    ) else {
        return;
    };
    // SAFETY: both strings are NUL-terminated and outlive the calls. A null
    // buffer with size 0 only asks whether the attribute exists.
    let present =
        unsafe { libc::getxattr(file.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 };
    if present {
        return;
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let value = crate::quarantine_value(seconds, &app_name());
    // SAFETY: as above, and `value` is read for its length only.
    let result = unsafe {
        libc::setxattr(
            file.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if result == 0 {
        log::info!("quarantined a download that arrived without the flag");
        log::debug!("quarantined {}", path.display());
    } else {
        log::warn!(
            "could not quarantine a download: {}",
            std::io::Error::last_os_error()
        );
        log::debug!("the download not quarantined is {}", path.display());
    }
}

/// The app's name, from the bundle it runs in: `Orbit Browser` for
/// `/Applications/Orbit Browser.app/Contents/MacOS/...`.
fn app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.ancestors()
                .filter_map(|dir| {
                    dir.file_name()?
                        .to_str()?
                        .strip_suffix(".app")
                        .map(String::from)
                })
                .last()
        })
        .unwrap_or_else(|| "Browser".to_string())
}

/// [`PageState::may_go_to`], as a rule: a page held to `held` may go to
/// `url` from `showing` only if `url` is that page, give or take a fragment,
/// and is not `showing` again unless what shows is `broken`.
fn may_go(held: Option<&str>, showing: &str, broken: bool, url: &str) -> bool {
    let Some(held) = held else {
        return true;
    };
    // That page, its fragment aside: not another file or query.
    let page = url.split('#').next().unwrap_or_default();
    page == held && (url != showing || broken)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WELCOME: &str = "chrome-extension://core/orbit_bridge/welcome.html";

    #[test]
    fn a_page_not_held_goes_anywhere() {
        assert!(may_go(None, WELCOME, false, WELCOME));
        assert!(may_go(None, WELCOME, false, "https://example.com/"));
    }

    #[test]
    fn a_held_page_loads_from_the_empty_page_before_it() {
        assert!(may_go(Some(WELCOME), "data:text/html,", false, WELCOME));
        assert!(may_go(
            Some(WELCOME),
            "data:text/html,",
            false,
            &format!("{WELCOME}#import")
        ));
    }

    #[test]
    fn a_held_page_goes_nowhere_else() {
        let held = Some(WELCOME);
        // Back to the empty page, another site, another file, another query.
        assert!(!may_go(held, WELCOME, false, "data:text/html,"));
        assert!(!may_go(held, WELCOME, false, "https://example.com/"));
        assert!(!may_go(held, WELCOME, false, &format!("{WELCOME}.missing")));
        assert!(!may_go(held, WELCOME, false, &format!("{WELCOME}?x=1")));
    }

    #[test]
    fn a_held_page_reloads_only_when_broken() {
        let held = Some(WELCOME);
        assert!(!may_go(held, WELCOME, false, WELCOME));
        // Crashed, or its load failed: tried again.
        assert!(may_go(held, WELCOME, true, WELCOME));
    }

    #[test]
    fn a_click_with_modifiers_says_where_it_wants_to_go() {
        assert_eq!(
            disposition(WindowOpenDisposition::NEW_BACKGROUND_TAB),
            Some(Disposition::BackgroundTab)
        );
        assert_eq!(
            disposition(WindowOpenDisposition::NEW_FOREGROUND_TAB),
            Some(Disposition::ForegroundTab)
        );
        // A plain navigation stays where it is.
        assert_eq!(disposition(WindowOpenDisposition::CURRENT_TAB), None);
    }

    #[test]
    fn every_way_of_dying_is_reported_as_something() {
        assert_eq!(
            crash_kind(TerminationStatus::PROCESS_OOM),
            CrashKind::OutOfMemory
        );
        assert_eq!(
            crash_kind(TerminationStatus::PROCESS_WAS_KILLED),
            CrashKind::Killed
        );
        assert_eq!(
            crash_kind(TerminationStatus::ABNORMAL_TERMINATION),
            CrashKind::Crashed
        );
    }
}
