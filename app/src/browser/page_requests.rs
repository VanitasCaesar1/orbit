//! The strips above a page for what it is waiting on the user for: `alert` and
//! its kin, "Leave site?", HTTP sign-in, client certificates, and a page that
//! has stopped responding.
//!
//! Each belongs to its tab. A tab in the background waits, with a mark on its
//! row, and shows its strip when it is shown: nothing a page does can take the
//! window from whatever the user is doing.
//!
//! Closing a tab asks its page first, so `beforeunload` gets its say. The tab
//! goes when the page agrees (`WebviewEvent::CloseRequested`), and stays if the
//! user chooses to. A page that does not answer in time is closed anyway.

use std::{collections::HashMap, time::Duration};

use gpui::{
    div, prelude::*, px, rgba, AnyElement, App, Context, Div, ElementId, Entity, FocusHandle,
    Focusable, KeyDownEvent, MouseButton, Role, SharedString, Stateful, Window,
};
use gpui_cef::{ClientCertificate, DialogKind, PageAnswer, PageRequest, Webview};

use super::{
    notice,
    page_ui::{is_web_address, one_line},
    BrowserWindow, Tab,
};
use crate::{style::*, text_input::TextInput, url::display_host};

/// How long a page gets to agree to close before it is closed anyway.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How much of what a page says is shown. It could say anything, at any length.
const MAX_MESSAGE: usize = 300;

/// One window's requests in progress.
#[derive(Default)]
pub(super) struct PageRequests {
    /// Tabs on their way out, waiting for their pages.
    closing: HashMap<u64, Closing>,
    /// The strip showing, while it has a field or the keyboard to look after.
    shown: Option<ShownRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Closing {
    /// The page has been asked, and has not answered.
    Asked,
    /// It has agreed to go, or run out of time.
    Agreed,
}

/// What `close_tab` does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseStep {
    /// Ask the page, and come back when it answers.
    AskPage,
    /// The page has been asked already: keep waiting for it.
    Wait,
    /// Nothing stands in the way.
    Close,
}

fn next_close_step(closing: Option<Closing>, has_page: bool) -> CloseStep {
    match closing {
        Some(Closing::Agreed) => CloseStep::Close,
        Some(Closing::Asked) => CloseStep::Wait,
        None if has_page => CloseStep::AskPage,
        None => CloseStep::Close,
    }
}

struct ShownRequest {
    tab: u64,
    id: u64,
    /// Takes the keyboard for a strip with no field in it.
    focus: FocusHandle,
    fields: Fields,
}

enum Fields {
    None,
    Prompt(Entity<TextInput>),
    SignIn {
        username: Entity<TextInput>,
        password: Entity<TextInput>,
    },
}

fn is_leave_prompt(request: &PageRequest) -> bool {
    matches!(
        request,
        PageRequest::Dialog {
            kind: DialogKind::BeforeUnload { .. },
            ..
        }
    )
}

/// Whether a request is worth moving the keyboard for. Not a certificate or a
/// frozen page: those can wait, and typing should not land on their buttons.
/// Nor a sign-in for something embedded in the page, or an ad could catch
/// what is being typed into the page.
fn takes_keyboard(request: &PageRequest) -> bool {
    matches!(
        request,
        PageRequest::Dialog { .. } | PageRequest::Auth { for_page: true, .. }
    )
}

/// Who is talking. Only a web address names anyone: a `data:` address is
/// whatever the page wants it to read as.
fn speaker(origin: &str) -> String {
    if is_web_address(origin) {
        display_host(origin)
    } else {
        "This page".into()
    }
}

/// What a dialog's strip says: its heading, then the page's message, if it gets
/// to give one. `beforeunload` does not: Chromium stopped showing what pages
/// put there, because of what they put there.
fn dialog_text(kind: &DialogKind, origin: &str, message: &str) -> (String, Option<String>) {
    match kind {
        DialogKind::BeforeUnload { is_reload } => (
            if *is_reload {
                "Reload this site?"
            } else {
                "Leave this site?"
            }
            .into(),
            Some("Changes you made may not be saved.".into()),
        ),
        _ => {
            let message = one_line(message, MAX_MESSAGE);
            (
                format!("{} says", speaker(origin)),
                (!message.is_empty()).then_some(message),
            )
        }
    }
}

/// A dialog's buttons: the one that turns it down, if it has one, and the one
/// that goes ahead.
fn dialog_buttons(kind: &DialogKind) -> (Option<&'static str>, &'static str) {
    match kind {
        DialogKind::Alert => (None, "OK"),
        DialogKind::Confirm | DialogKind::Prompt { .. } => (Some("Cancel"), "OK"),
        DialogKind::BeforeUnload { is_reload: false } => (Some("Stay"), "Leave"),
        DialogKind::BeforeUnload { is_reload: true } => (Some("Stay"), "Reload"),
    }
}

/// Who wants a password. A server's realm is left out: it is free text the
/// server picks, and "Enter your Google password" reads well in a sign-in strip.
fn sign_in_heading(host: &str, is_proxy: bool) -> String {
    if is_proxy {
        format!("The proxy {host} wants you to sign in")
    } else {
        format!("{host} wants you to sign in")
    }
}

/// A card over the page for request `id`: see `notice`.
fn strip(
    name: &'static str,
    id: u64,
    icon_name: &'static str,
    body: impl IntoElement,
    buttons: Vec<AnyElement>,
) -> Stateful<Div> {
    notice::card(
        ElementId::NamedInteger(name.into(), id),
        icon_name,
        body,
        buttons,
    )
}

fn strip_button(
    name: &'static str,
    id: u64,
    label: impl Into<SharedString>,
    primary: bool,
) -> Stateful<Div> {
    notice::button(ElementId::NamedInteger(name.into(), id), label, primary)
}

impl BrowserWindow {
    /// Follows what a new webview is waiting on.
    pub(super) fn watch_page_requests(
        tab_id: u64,
        webview: &Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.observe_in(webview, window, move |this, webview, window, cx| {
            // Closing the tab was the user's own doing, so this one prompt may
            // come forward, or the tab would seem to refuse to close.
            let closing = this.page_ui.requests.closing.get(&tab_id) == Some(&Closing::Asked);
            // Never over a first run's welcome page: the tab stays, asking,
            // for once the browser is open.
            if closing
                && !this.is_onboarding()
                && this.active != Some(tab_id)
                && webview.read(cx).page_requests().iter().any(is_leave_prompt)
            {
                this.activate(tab_id, window, cx);
            }
        })
        .detach();
        cx.observe_release(webview, move |this, _, _| {
            this.page_ui.requests.closing.remove(&tab_id);
        })
        .detach();
    }

    /// Whether `id` has to wait for its page before it can close, which this
    /// starts. Runs before anything else in `close_tab`.
    pub(super) fn ask_page_to_close(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let page = self.page_of(id);
        let closing = self.page_ui.requests.closing.get(&id).copied();
        let step = next_close_step(closing, page.is_some());
        if step == CloseStep::Wait {
            return true;
        }
        let Some(page) = page.filter(|_| step == CloseStep::AskPage) else {
            self.page_ui.requests.closing.remove(&id);
            return false;
        };
        self.page_ui.requests.closing.insert(id, Closing::Asked);
        page.read(cx).close_gracefully();
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(CLOSE_TIMEOUT).await;
            let keep_waiting =
                this.update_in(cx, |this, window, cx| this.close_timed_out(id, window, cx));
            if !matches!(keep_waiting, Ok(true)) {
                break;
            }
        })
        .detach();
        true
    }

    /// The page has agreed to close: the next `close_tab` goes through.
    pub(super) fn page_may_close(&mut self, id: u64) {
        self.page_ui.requests.closing.insert(id, Closing::Agreed);
    }

    /// Time is up for a page asked to close. Says whether to keep waiting,
    /// which is only for the user's answer to "Leave site?". An `alert` does
    /// not count: a page can keep those coming for ever.
    fn close_timed_out(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.page_ui.requests.closing.contains_key(&id) {
            return false;
        }
        let asking_user = self
            .page_of(id)
            .is_some_and(|page| page.read(cx).page_requests().iter().any(is_leave_prompt));
        if asking_user {
            return true;
        }
        self.page_may_close(id);
        self.close_tab(id, window, cx);
        false
    }

    /// Gives page `tab` its answer to `request`.
    fn answer_page(&mut self, tab: u64, request: u64, answer: PageAnswer, cx: &mut Context<Self>) {
        let Some(page) = self.page_of(tab) else {
            return;
        };
        let page = page.read(cx);
        let stayed = answer == PageAnswer::Cancel
            && page
                .page_requests()
                .iter()
                .any(|asked| asked.id() == request && is_leave_prompt(asked));
        page.answer_page_request(request, answer);
        if stayed {
            self.page_ui.requests.closing.remove(&tab);
        }
        cx.notify();
    }

    /// Enter on the strip showing.
    fn accept_shown(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = &self.page_ui.requests.shown else {
            return;
        };
        let answer = match &shown.fields {
            Fields::None => PageAnswer::Accept {
                text: String::new(),
            },
            Fields::Prompt(input) => PageAnswer::Accept {
                text: input.read(cx).text().to_string(),
            },
            Fields::SignIn { username, password } => PageAnswer::Credentials {
                username: username.read(cx).text().to_string(),
                password: password.read(cx).text().to_string(),
            },
        };
        let (tab, id) = (shown.tab, shown.id);
        self.answer_page(tab, id, answer, cx);
    }

    /// Esc on the strip showing.
    fn cancel_shown(&mut self, cx: &mut Context<Self>) {
        if let Some(shown) = &self.page_ui.requests.shown {
            let (tab, id) = (shown.tab, shown.id);
            self.answer_page(tab, id, PageAnswer::Cancel, cx);
        }
    }

    /// Tab between the username and the password.
    fn next_sign_in_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &self.page_ui.requests.shown else {
            return;
        };
        if let Fields::SignIn { username, password } = &shown.fields {
            let username = username.focus_handle(cx);
            let next = if username.is_focused(window) {
                password.focus_handle(cx)
            } else {
                username
            };
            window.focus(&next, cx);
        }
    }

    fn on_strip_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "enter" => self.accept_shown(cx),
            "escape" => self.cancel_shown(cx),
            "tab" => self.next_sign_in_field(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Keeps the strip's fields and the keyboard with the request showing. A
    /// new one gets fresh fields; one that has gone gives the keyboard back.
    fn sync_shown_request(
        &mut self,
        request: Option<&(u64, PageRequest)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wanted = request.map(|(tab, request)| (*tab, request.id()));
        let shown = &self.page_ui.requests.shown;
        if wanted == shown.as_ref().map(|shown| (shown.tab, shown.id)) {
            return;
        }
        let had_keyboard = self
            .page_ui
            .requests
            .shown
            .take()
            .is_some_and(|left| left.focus.contains_focused(window, cx));
        let Some((tab, request)) = request else {
            // Not from inside rendering: CEF is told as focus moves.
            if had_keyboard {
                cx.defer_in(window, |this, window, cx| this.focus_page(window, cx));
            }
            return;
        };
        let field = |placeholder: &'static str, text: &str, cx: &mut Context<Self>| {
            let text = text.to_string();
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, cx);
                input.set_text(text, true, cx);
                input
            })
        };
        let fields = match request {
            PageRequest::Dialog {
                kind: DialogKind::Prompt { default_text },
                ..
            } => Fields::Prompt(field("", default_text, cx)),
            PageRequest::Auth { .. } => Fields::SignIn {
                username: field("Username", "", cx),
                password: cx.new(|cx| TextInput::new("Password", cx).masked()),
            },
            _ => Fields::None,
        };
        let focus = cx.focus_handle();
        let keyboard = match &fields {
            Fields::Prompt(input)
            | Fields::SignIn {
                username: input, ..
            } => input.focus_handle(cx),
            Fields::None => focus.clone(),
        };
        self.page_ui.requests.shown = Some(ShownRequest {
            tab: *tab,
            id: request.id(),
            focus,
            fields,
        });
        if takes_keyboard(request) && self.command_bar.is_none() {
            cx.defer_in(window, move |_, window, cx| window.focus(&keyboard, cx));
        } else if had_keyboard {
            cx.defer_in(window, |this, window, cx| this.focus_page(window, cx));
        }
    }

    fn render_dialog(
        &self,
        tab: u64,
        id: u64,
        kind: &DialogKind,
        origin: &str,
        message: &str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (heading, detail) = dialog_text(kind, origin, message);
        let (cancel, accept) = dialog_buttons(kind);
        let field = match self.page_ui.requests.shown.as_ref().map(|s| &s.fields) {
            Some(Fields::Prompt(input)) => Some(notice::field(input).mt_2()),
            _ => None,
        };
        let cancel = cancel.map(|label| {
            strip_button("dialog-cancel", id, label, false)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_page(tab, id, PageAnswer::Cancel, cx)
                }))
                .into_any_element()
        });
        let accept = strip_button("dialog-accept", id, accept, true)
            .on_click(cx.listener(|this, _, _, cx| this.accept_shown(cx)))
            .into_any_element();
        strip(
            "dialog",
            id,
            "message-circle",
            notice::text(heading, detail).children(field),
            cancel.into_iter().chain([accept]).collect(),
        )
    }

    fn render_sign_in(
        &self,
        tab: u64,
        id: u64,
        host: &str,
        is_proxy: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let fields = match self.page_ui.requests.shown.as_ref().map(|s| &s.fields) {
            Some(Fields::SignIn { username, password }) => Some(
                div()
                    .flex()
                    .gap_2()
                    .mt_2()
                    .child(notice::field(username))
                    .child(notice::field(password)),
            ),
            _ => None,
        };
        let cancel =
            strip_button("sign-in-cancel", id, "Cancel", false)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_page(tab, id, PageAnswer::Cancel, cx)
                }))
                .into_any_element();
        let accept = strip_button("sign-in-accept", id, "Sign In", true)
            .on_click(cx.listener(|this, _, _, cx| this.accept_shown(cx)))
            .into_any_element();
        strip(
            "sign-in",
            id,
            "key",
            notice::text(sign_in_heading(host, is_proxy), None).children(fields),
            vec![cancel, accept],
        )
    }

    fn render_certificates(
        &self,
        tab: u64,
        id: u64,
        host: &str,
        certificates: &[ClientCertificate],
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let rows = certificates.iter().enumerate().map(|(index, certificate)| {
            div()
                .id(ElementId::NamedInteger("certificate".into(), index as u64))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "{}, issued by {}",
                    certificate.subject, certificate.issuer
                )))
                .flex()
                .flex_col()
                .px_2()
                .py(px(3.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(|style| style.bg(rgba(colors().glass_hover)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_page(tab, id, PageAnswer::Certificate(index), cx)
                }))
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .text_color(rgba(colors().text))
                        .child(SharedString::from(certificate.subject.clone())),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(rgba(colors().text_dim))
                        .child(SharedString::from(format!(
                            "Issued by {}",
                            certificate.issuer
                        ))),
                )
        });
        let rows: Vec<_> = rows.collect();
        let heading = format!("Choose a certificate to identify yourself to {host}");
        let cancel =
            strip_button("certificates-cancel", id, "Cancel", false)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_page(tab, id, PageAnswer::Cancel, cx)
                }))
                .into_any_element();
        strip(
            "certificates",
            id,
            "lock",
            notice::text(heading, None).child(
                div()
                    .id("certificate-list")
                    .flex()
                    .flex_col()
                    .mt_1()
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .children(rows),
            ),
            vec![cancel],
        )
    }

    fn render_unresponsive(&self, tab: u64, id: u64, cx: &mut Context<Self>) -> Stateful<Div> {
        let wait = strip_button("unresponsive-wait", id, "Wait", false)
            .on_click(
                cx.listener(move |this, _, _, cx| this.answer_page(tab, id, PageAnswer::Wait, cx)),
            )
            .into_any_element();
        let end = strip_button("unresponsive-end", id, "End Process", true)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.answer_page(tab, id, PageAnswer::EndProcess, cx)
            }))
            .into_any_element();
        strip(
            "unresponsive",
            id,
            "hourglass",
            notice::text("This page isn't responding", None),
            vec![wait, end],
        )
    }

    /// The strip for what the active page is waiting on, oldest first.
    pub(super) fn render_page_requests(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tab = self.active;
        let oldest = self
            .active_webview()
            .and_then(|page| page.read(cx).page_requests().into_iter().next());
        let request = tab.zip(oldest);
        self.sync_shown_request(request.as_ref(), window, cx);
        let (tab, request) = request?;
        let strip = match &request {
            PageRequest::Dialog {
                id,
                kind,
                origin,
                message,
            } => self.render_dialog(tab, *id, kind, origin, message, cx),
            PageRequest::Auth {
                id, host, is_proxy, ..
            } => self.render_sign_in(tab, *id, host, *is_proxy, cx),
            PageRequest::ClientCertificate {
                id,
                host,
                certificates,
            } => self.render_certificates(tab, *id, host, certificates, cx),
            PageRequest::Unresponsive { id } => self.render_unresponsive(tab, *id, cx),
        };
        let focus = self.page_ui.requests.shown.as_ref().map(|s| &s.focus);
        Some(match focus.filter(|_| takes_keyboard(&request)) {
            Some(focus) => strip
                .track_focus(focus)
                .on_key_down(cx.listener(Self::on_strip_key))
                .into_any_element(),
            None => strip.into_any_element(),
        })
    }

    /// A dot on the row of a tab with a strip waiting to be seen.
    pub(super) fn render_request_mark(&self, tab: &Tab, cx: &App) -> Option<Div> {
        if self.active == Some(tab.id) {
            return None;
        }
        let page = tab.webview.as_ref()?.read(cx);
        let waiting = !page.page_requests().is_empty() || !page.permission_requests().is_empty();
        waiting.then(|| {
            div()
                .flex_shrink_0()
                .size(px(8.))
                .rounded_full()
                .bg(rgba(colors().accent))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_with_a_page_asks_it_before_closing() {
        assert_eq!(next_close_step(None, true), CloseStep::AskPage);
    }

    #[test]
    fn a_tab_with_nothing_loaded_just_closes() {
        assert_eq!(next_close_step(None, false), CloseStep::Close);
    }

    #[test]
    fn closing_again_while_the_page_is_thinking_does_not_skip_its_prompt() {
        assert_eq!(next_close_step(Some(Closing::Asked), true), CloseStep::Wait);
    }

    #[test]
    fn a_page_that_agreed_is_closed_without_being_asked_again() {
        assert_eq!(
            next_close_step(Some(Closing::Agreed), true),
            CloseStep::Close
        );
    }

    #[test]
    fn a_dialog_says_who_is_talking() {
        let (heading, detail) = dialog_text(&DialogKind::Alert, "https://www.a.com/x", "Hello");
        assert_eq!(heading, "a.com says");
        assert_eq!(detail.as_deref(), Some("Hello"));
    }

    #[test]
    fn a_page_cannot_name_itself_with_a_data_address() {
        let (heading, _) = dialog_text(
            &DialogKind::Alert,
            "data:text/html,https://bank.com/",
            "Hello",
        );
        assert_eq!(heading, "This page says");
    }

    #[test]
    fn an_empty_message_is_no_message() {
        let (_, detail) = dialog_text(&DialogKind::Confirm, "https://a.com/", "  \n ");
        assert_eq!(detail, None);
    }

    #[test]
    fn leaving_a_site_ignores_what_the_page_has_to_say() {
        let leaving = DialogKind::BeforeUnload { is_reload: false };
        let (heading, detail) = dialog_text(&leaving, "https://a.com/", "Your PC is infected");
        assert_eq!(heading, "Leave this site?");
        assert_eq!(
            detail.as_deref(),
            Some("Changes you made may not be saved.")
        );
        assert_eq!(dialog_buttons(&leaving), (Some("Stay"), "Leave"));
    }

    #[test]
    fn reloading_says_reload() {
        let reloading = DialogKind::BeforeUnload { is_reload: true };
        assert_eq!(dialog_text(&reloading, "", "").0, "Reload this site?");
        assert_eq!(dialog_buttons(&reloading), (Some("Stay"), "Reload"));
    }

    #[test]
    fn an_alert_has_one_button_and_a_confirm_two() {
        assert_eq!(dialog_buttons(&DialogKind::Alert), (None, "OK"));
        assert_eq!(dialog_buttons(&DialogKind::Confirm), (Some("Cancel"), "OK"));
    }

    #[test]
    fn a_long_message_fits_in_a_strip() {
        let (_, message) = dialog_text(&DialogKind::Alert, "", &"Long text\n\n".repeat(1000));
        let message = message.unwrap();
        assert_eq!(message.chars().count(), MAX_MESSAGE + 1);
        assert!(message.ends_with('…'));
        assert!(!message.contains('\n'));
    }

    #[test]
    fn a_sign_in_never_repeats_the_server_s_own_words() {
        assert_eq!(
            sign_in_heading("staging.a.com", false),
            "staging.a.com wants you to sign in"
        );
        assert_eq!(
            sign_in_heading("proxy.a.com", true),
            "The proxy proxy.a.com wants you to sign in"
        );
    }

    #[test]
    fn only_dialogs_and_sign_ins_take_the_keyboard() {
        let dialog = PageRequest::Dialog {
            id: 1,
            kind: DialogKind::Alert,
            origin: String::new(),
            message: String::new(),
        };
        assert!(takes_keyboard(&dialog));
        let sign_in = |for_page| PageRequest::Auth {
            id: 1,
            host: String::new(),
            realm: String::new(),
            is_proxy: false,
            for_page,
        };
        assert!(takes_keyboard(&sign_in(true)));
        assert!(!takes_keyboard(&sign_in(false)));
        assert!(!takes_keyboard(&PageRequest::Unresponsive { id: 1 }));
    }

    #[test]
    fn only_before_unload_counts_as_leaving() {
        let leaving = PageRequest::Dialog {
            id: 1,
            kind: DialogKind::BeforeUnload { is_reload: false },
            origin: String::new(),
            message: String::new(),
        };
        assert!(is_leave_prompt(&leaving));
        assert!(!is_leave_prompt(&PageRequest::Unresponsive { id: 1 }));
    }
}
