//! Web notifications, seen from the tabs: a page asks, the strip above it
//! answers, macOS shows, and a click comes back to the tab.

use futures::{channel::mpsc, StreamExt as _};
use gpui::{App, Context, Entity, Global, WindowHandle};
use gpui_cef::{MediaPermissions, Webview};
use serde_json::json;

use super::{
    meeting,
    page_events::{channel_trusts, open_channel},
    BrowserWindow,
};
use crate::{
    notifications::{
        parse,
        system::{self, Events, SystemEvent},
        system_id, Center, Deliveries, Delivery, Gate, Message, Notice, Passed, Permission,
        SystemNotice, RECEIVER,
    },
    page_channel::{origin_of, reply_script},
    url::display_host,
};

/// The page a notification belongs to. Tab ids are only unique per window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Owner {
    window: WindowHandle<BrowserWindow>,
    tab: u64,
}

/// The app's one line to macOS.
struct Notifier {
    events: Events,
    gate: Gate<SystemNotice>,
    delivered: Deliveries<Owner>,
}

impl Global for Notifier {}

/// One window's requests still waiting on the user, by tab.
#[derive(Default)]
pub(super) struct Asking {
    strips: std::collections::HashMap<u64, u64>,
    /// What a private window was told, by origin. It lasts as long as the
    /// window, and is not written anywhere.
    answers: std::collections::HashMap<String, bool>,
}

/// The answer a private window goes by: its own, unless the site is blocked.
fn private_answer(saved: Option<bool>, here: Option<bool>) -> Option<bool> {
    saved.filter(|allowed| !allowed).or(here)
}

/// Starts listening to macOS, before anything is shown.
pub fn start(cx: &mut App) {
    let (events, mut received) = mpsc::unbounded();
    system::start(events.clone());
    cx.set_global(Notifier {
        events,
        gate: Gate::default(),
        delivered: Deliveries::default(),
    });
    cx.spawn(async move |cx| {
        while let Some(event) = received.next().await {
            cx.update(|cx| on_system_event(event, cx));
        }
    })
    .detach();
}

fn on_system_event(event: SystemEvent, cx: &mut App) {
    match event {
        SystemEvent::Decided(center) => {
            let notifier = cx.global_mut::<Notifier>();
            let held = notifier.gate.decide(center);
            let events = notifier.events.clone();
            for notice in &held {
                system::post(center, notice, events.clone());
            }
            if center == Center::None {
                tell_user(
                    concat!(
                        "macOS is blocking ",
                        crate::brand::short_name!(),
                        "'s notifications."
                    ),
                    cx,
                );
            }
        }
        SystemEvent::Shown(id) => {
            tell_page(&id, "shown", cx);
        }
        SystemEvent::Failed(id) => {
            tell_page(&id, "failed", cx);
            cx.global_mut::<Notifier>().delivered.take(&id);
        }
        SystemEvent::Clicked(id) => {
            let Some(delivery) = cx.global_mut::<Notifier>().delivered.take(&id) else {
                // From before a restart: Orbit coming forward is all that is left.
                cx.activate(true);
                return;
            };
            cx.activate(true);
            let Owner { window, tab } = delivery.target;
            window
                .update(cx, |this, window, cx| {
                    window.activate_window();
                    // Something to show, as a link from another app is: a
                    // first run ends, its page left as a tab.
                    this.leave_onboarding(true, window, cx);
                    this.activate(tab, window, cx);
                    this.notify_page(tab, &delivery.page_id, "clicked", cx);
                })
                .ok();
        }
    }
}

/// Reports to the page that showed a notification. A page gone by now is told
/// nothing.
fn tell_page(system_id: &str, event: &str, cx: &mut App) {
    let Some(delivery) = cx.global::<Notifier>().delivered.find(system_id) else {
        return;
    };
    let (Owner { window, tab }, page_id) = (delivery.target, delivery.page_id.clone());
    window
        .update(cx, |this, _, cx| this.notify_page(tab, &page_id, event, cx))
        .ok();
}

fn tell_user(text: &'static str, cx: &mut App) {
    let window = cx
        .windows()
        .into_iter()
        .find_map(|window| window.downcast::<BrowserWindow>());
    if let Some(window) = window {
        window
            .update(cx, |this, _, cx| this.show_toast(text, cx))
            .ok();
    }
}

/// Answers a script's hello: its token, and what it may do.
fn say_hello(webview: &Entity<Webview>, origin: Option<&str>, answer: Option<bool>, cx: &mut App) {
    let permission = Permission::of(origin, answer);
    let token = origin.map(|origin| open_channel(webview, origin, cx));
    let reply = json!({ "token": token, "permission": permission.as_str() });
    webview.read(cx).eval(&reply_script(RECEIVER, &reply));
}

/// See [`super::page_events::wants_a_tab`].
pub(super) fn wants_a_tab(webview: &Entity<Webview>, text: &str, cx: &mut App) -> bool {
    let Some((message, token)) = parse(text) else {
        return false;
    };
    let origin = origin_of(&webview.read(cx).url());
    if message == Message::Hello {
        let answer = origin.as_deref().and_then(meeting::notifications_allowed);
        say_hello(webview, origin.as_deref(), answer, cx);
        return false;
    }
    message != Message::Ready
        && origin.is_some_and(|origin| channel_trusts(webview, token.as_deref(), &origin, cx))
}

impl BrowserWindow {
    pub(super) fn tab_webview(&self, tab_id: u64) -> Option<gpui::Entity<Webview>> {
        self.all_tabs()
            .find(|tab| tab.id == tab_id)?
            .webview
            .clone()
    }

    fn notify_page(&self, tab_id: u64, page_id: &str, event: &str, cx: &mut Context<Self>) {
        if let Some(webview) = self.tab_webview(tab_id) {
            let reply = json!({ "id": page_id, "event": event });
            webview.read(cx).eval(&reply_script(RECEIVER, &reply));
        }
    }

    /// What this window has decided about notifications from `origin`.
    pub(super) fn notifications_answer(&self, origin: &str) -> Option<bool> {
        let saved = meeting::notifications_allowed(origin);
        if self.is_private() {
            private_answer(saved, self.asking.answers.get(origin).copied())
        } else {
            saved
        }
    }

    /// A message from a page's notification script. The site is whatever the
    /// tab's address says, whatever the message may claim.
    pub(super) fn on_notification_message(
        &mut self,
        tab_id: u64,
        text: &str,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let (Some((message, token)), Some(webview)) = (parse(text), self.tab_webview(tab_id))
        else {
            return;
        };
        let origin = origin_of(&webview.read(cx).url());
        if message == Message::Hello {
            let answer = origin
                .as_deref()
                .and_then(|origin| self.notifications_answer(origin));
            say_hello(&webview, origin.as_deref(), answer, cx);
            return;
        }
        let Some(origin) =
            origin.filter(|origin| channel_trusts(&webview, token.as_deref(), origin, cx))
        else {
            return;
        };
        let page = webview.read(cx);
        let remembered = self.notifications_answer(&origin);
        let permission = Permission::of(Some(&origin), remembered);
        match message {
            Message::Hello => {}
            // Whatever the last document asked, nobody is waiting any more.
            Message::Ready => {
                if let Some(strip) = self.asking.strips.remove(&tab_id) {
                    page.withdraw_permission(strip);
                }
            }
            Message::Ask if permission != Permission::Default => {
                let reply = json!({ "permission": permission.as_str() });
                page.eval(&reply_script(RECEIVER, &reply));
            }
            Message::Ask => {
                self.asking.strips.entry(tab_id).or_insert_with(|| {
                    let wants = MediaPermissions {
                        notifications: true,
                        ..Default::default()
                    };
                    page.ask_permission(&origin, wants)
                });
            }
            Message::Show(notice) if permission == Permission::Granted => {
                self.show_notification(tab_id, &origin, notice, window, cx)
            }
            Message::Show(notice) => {
                let reply = json!({ "id": notice.id, "event": "failed" });
                page.eval(&reply_script(RECEIVER, &reply));
            }
            Message::Close { id } => {
                let owner = window.window_handle().downcast().map(|window| Owner {
                    window,
                    tab: tab_id,
                });
                let Some(owner) = owner else { return };
                let notifier = cx.global_mut::<Notifier>();
                if let Some(delivery) = notifier.delivered.take_from_page(&owner, &id) {
                    remove_from_screen(&notifier.gate, &delivery.system_id);
                }
            }
        }
    }

    fn show_notification(
        &mut self,
        tab_id: u64,
        origin: &str,
        notice: Notice,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(window) = window.window_handle().downcast::<BrowserWindow>() else {
            return;
        };
        let system_id = system_id(origin, &notice);
        let owner = Owner {
            window,
            tab: tab_id,
        };
        let notifier = cx.global_mut::<Notifier>();
        let replaced = notifier.delivered.add(Delivery {
            system_id: system_id.clone(),
            page_id: notice.id,
            target: owner,
        });
        let system_notice = SystemNotice {
            id: system_id,
            title: notice.title,
            site: display_host(origin),
            body: notice.body,
            group: origin.to_string(),
            silent: notice.silent,
        };
        let events = notifier.events.clone();
        match notifier.gate.pass(system_notice) {
            Passed::Send(notice, center) => system::post(center, &notice, events),
            Passed::Held { ask: true } => system::ask(events),
            Passed::Held { ask: false } => {}
        }
        // A tag shared with another tab: the page that showed it first
        // handles its own replacements, this is for the other tab's.
        if let Some(replaced) = replaced.filter(|replaced| replaced.target != owner) {
            let Owner { window, tab } = replaced.target;
            window
                .update(cx, |this, _, cx| {
                    this.notify_page(tab, &replaced.page_id, "closed", cx)
                })
                .ok();
        }
    }

    /// The user answered a notifications request in the strip, one of Orbit's
    /// or Chromium's own. Tells every tab of the site in this window.
    pub(super) fn on_notifications_answered(
        &mut self,
        tab_id: u64,
        origin: &str,
        allow: bool,
        cx: &mut Context<Self>,
    ) {
        self.asking.strips.remove(&tab_id);
        if self.is_private() {
            self.asking.answers.insert(origin.to_string(), allow);
        } else {
            meeting::remember_notifications(origin, allow);
        }
        let permission = Permission::of(Some(origin), Some(allow));
        let reply = json!({ "permission": permission.as_str() });
        let script = reply_script(RECEIVER, &reply);
        for tab in self.all_tabs() {
            if let Some(webview) = &tab.webview {
                let page = webview.read(cx);
                if origin_of(&page.url()).as_deref() == Some(origin) {
                    page.eval(&script);
                }
            }
        }
        if allow {
            let notifier = cx.global_mut::<Notifier>();
            if notifier.gate.open_early() {
                system::ask(notifier.events.clone());
            }
        }
    }

    /// Lets go of a tab going to another window: the question it has waiting.
    pub(super) fn strip_leaving(&mut self, tab_id: u64) -> Option<u64> {
        self.asking.strips.remove(&tab_id)
    }

    /// Takes over a tab that was `old_tab` in `from`, with its notifications
    /// and the question it has waiting.
    pub(super) fn notifications_arrived(
        &mut self,
        tab_id: u64,
        (from, old_tab): (WindowHandle<BrowserWindow>, u64),
        strip: Option<u64>,
        window: WindowHandle<BrowserWindow>,
        cx: &mut App,
    ) {
        if let Some(strip) = strip {
            self.asking.strips.insert(tab_id, strip);
        }
        let old = Owner {
            window: from,
            tab: old_tab,
        };
        let new = Owner {
            window,
            tab: tab_id,
        };
        cx.global_mut::<Notifier>().delivered.move_to(&old, new);
    }

    /// Clears what a tab that is gone had on screen and in the strip.
    pub(super) fn forget_notifications(
        &mut self,
        tab_id: u64,
        window: WindowHandle<BrowserWindow>,
        cx: &mut Context<Self>,
    ) {
        self.asking.strips.remove(&tab_id);
        let notifier = cx.global_mut::<Notifier>();
        let owner = Owner {
            window,
            tab: tab_id,
        };
        for delivery in notifier.delivered.take_all(&owner) {
            remove_from_screen(&notifier.gate, &delivery.system_id);
        }
    }
}

fn remove_from_screen(gate: &Gate<SystemNotice>, system_id: &str) {
    if let Gate::Open(center) = gate {
        system::remove(*center, system_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_window_goes_by_its_own_answer_unless_blocked() {
        assert_eq!(private_answer(Some(true), None), None);
        assert_eq!(private_answer(None, Some(true)), Some(true));
        assert_eq!(private_answer(Some(false), Some(true)), Some(false));
    }
}
