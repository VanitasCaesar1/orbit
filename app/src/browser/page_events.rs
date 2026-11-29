//! What pages tell the window they are in. Each kind of event is handled with
//! the feature it belongs to; this only sorts them.

use gpui::{App, AsyncApp, Context, Entity, Global, Window};
use gpui_cef::{RuntimeEvent, Webview, WebviewEvent};

use super::BrowserWindow;
use crate::page_channel::Channels;

/// Every page's line to its scripts, app-wide: a page outlives its window.
#[derive(Default)]
struct PageChannels(Channels);

impl Global for PageChannels {}

fn channel_key(webview: &Entity<Webview>) -> u64 {
    webview.entity_id().as_u64()
}

/// The token for `webview`'s scripts while it shows `origin`.
pub(super) fn open_channel(webview: &Entity<Webview>, origin: &str, cx: &mut App) -> String {
    let key = channel_key(webview);
    if !cx.default_global::<PageChannels>().0.is_open(key) {
        cx.observe_release(webview, move |_, cx| {
            cx.default_global::<PageChannels>().0.close(key);
        })
        .detach();
    }
    cx.default_global::<PageChannels>().0.open(key, origin)
}

/// Whether a message quoting `token` comes from `webview`, which shows `origin`.
pub(super) fn channel_trusts(
    webview: &Entity<Webview>,
    token: Option<&str>,
    origin: &str,
    cx: &App,
) -> bool {
    cx.try_global::<PageChannels>()
        .is_some_and(|channels| channels.0.verify(channel_key(webview), token, origin))
}

/// A message from a page in no tab. Says whether it is one only a tab can
/// deal with.
pub(super) fn wants_a_tab(webview: &Entity<Webview>, message: &str, cx: &mut App) -> bool {
    if let Some(text) = message.strip_prefix(crate::notifications::PREFIX) {
        super::notifications::wants_a_tab(webview, text, cx)
    } else if let Some(text) = message.strip_prefix(super::share::PREFIX) {
        super::share::wants_a_tab(webview, text, cx)
    } else {
        false
    }
}

impl BrowserWindow {
    /// Calls and extensions listen for their own messages.
    pub(super) fn on_page_message(
        &mut self,
        tab_id: u64,
        message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(text) = message.strip_prefix(crate::notifications::PREFIX) {
            self.on_notification_message(tab_id, text, window, cx);
        } else if let Some(text) = message.strip_prefix(super::share::PREFIX) {
            self.on_share_message(tab_id, text, window, cx);
        } else if let Some(text) = message.strip_prefix(super::extensions::STORE_PREFIX) {
            self.on_store_message(tab_id, text, window, cx);
        }
    }

    pub(super) fn watch_page(
        tab_id: u64,
        webview: &Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Caught here, inside gpui's call, a panic over one event costs only
        // that event, as long as it was not inside an update of its own.
        cx.subscribe_in(webview, window, move |this, _, event, window, cx| {
            gpui_cef::guard("a page event", || {
                this.on_page_event(tab_id, event, window, cx)
            });
        })
        .detach();
        Self::watch_page_requests(tab_id, webview, window, cx);
        Self::watch_audio(tab_id, webview, cx);
    }

    fn on_page_event(
        &mut self,
        tab_id: u64,
        event: &WebviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A tab moved to another window leaves this subscription behind.
        if !self.all_tabs().any(|tab| tab.id == tab_id) {
            return;
        }
        match event {
            WebviewEvent::Message(message) => {
                self.on_idle_answer(tab_id, message, cx);
                self.on_orbit_page_message(tab_id, message, window, cx);
                self.on_page_message(tab_id, message, window, cx)
            }
            WebviewEvent::OpenUrl { url, disposition } => {
                self.open_from_page(tab_id, url, *disposition, window, cx)
            }
            WebviewEvent::PopupOpened {
                popup,
                url,
                disposition,
            } => self.adopt_popup(tab_id, *popup, url, *disposition, window, cx),
            WebviewEvent::PopupBlocked(_) => self.show_toast("Popup blocked", cx),
            WebviewEvent::ExternalUrl {
                url,
                frame_url,
                user_gesture,
                main_frame,
            } => self.on_external_url(tab_id, url, frame_url, *user_gesture, *main_frame, cx),
            WebviewEvent::Crashed(kind) => self.on_page_crashed(tab_id, *kind, cx),
            WebviewEvent::Fullscreen(fullscreen) => {
                self.on_page_fullscreen(tab_id, *fullscreen, window, cx)
            }
            WebviewEvent::ContextCommand { command, target } => {
                let page = self.page_of(tab_id);
                self.on_context_command(tab_id, page, *command, target, window, cx)
            }
            WebviewEvent::CloseRequested => {
                self.page_may_close(tab_id);
                self.on_page_close_requested(tab_id, window, cx)
            }
            WebviewEvent::StatusText(text) => self.on_status_text(tab_id, text, cx),
            WebviewEvent::PdfSaved { ok, .. } => self.on_pdf_saved(*ok, cx),
        }
    }
}

/// What happened to the browser as a whole. From the pump, with nothing of
/// gpui's borrowed.
pub fn on_runtime_event(event: RuntimeEvent, cx: &mut AsyncApp) {
    cx.update(|cx: &mut App| match event {
        RuntimeEvent::Relaunched(arguments) => super::links::open_arguments(&arguments, cx),
        RuntimeEvent::Download(update) => crate::downloads::update(update, cx),
    });
}
