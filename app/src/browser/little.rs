//! Little windows of Orbit's own, for pages that are only passing through: a
//! small scripted popup, like a sign-in window, a shift-clicked link, as
//! Arc's Peek has it, and, if turned on, links from other apps, as Arc's
//! Little Arc has them.
//!
//! The page moves between windows the way a call does, so one button takes it
//! out of here into a full tab, opener and all. A little window has no room
//! for the strips above a page, so a page that needs to ask something moves
//! to a tab by itself, where the question can be seen.
//!
//! A tab dragged out of its window gets one too. That one is not passing
//! through: it sits among the other windows rather than over them, it is in
//! the session, so it is there again after a quit, and the button puts back
//! the tab it was. Closed, its page goes to the archive.

use gpui::{
    div, point, prelude::*, px, rgba, size, App, Bounds, Context, DisplayId, ElementId, Entity,
    Focusable, MouseButton, Pixels, SharedString, Size, Subscription, Task, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use gpui_cef::{Disposition, EditCommand, EphemeralStore, PopupId, Webview, WebviewEvent};

use super::{
    external::{self, Ask, Considered},
    links::{adopted, frontmost_window, Carried, WindowStart},
    page_events, session, BrowserWindow, Tab,
};
use crate::{
    actions::*,
    session::{Placement, SavedLittle, SavedTab},
    style::*,
    url::display_host,
};

/// How tall the strip above the page is.
const BAR_HEIGHT: f32 = 40.;
/// Room left for the traffic lights.
const TRAFFIC_LIGHTS_ROOM: f32 = 80.;
/// The glass that shows beside and under the page, which is a card on it as
/// a page is in a browser window.
const INSET: f32 = 6.;
const PAGE_RADIUS: f32 = 10.;
/// A popup that did not say how big it wants to be, and a link.
const USUAL_SIZE: (f32, f32) = (520., 640.);
const LINK_SIZE: (f32, f32) = (820., 680.);
/// The smallest and largest size a page gets, whatever it asks for.
const MIN_SIZE: (f32, f32) = (320., 240.);
const MAX_SIZE: (f32, f32) = (900., 800.);

/// A popup's page size: what it asked for, within reason.
fn popup_size(asked: Option<(i32, i32)>) -> (f32, f32) {
    let (width, height) = asked.map_or(USUAL_SIZE, |(width, height)| (width as f32, height as f32));
    (
        width.clamp(MIN_SIZE.0, MAX_SIZE.0),
        height.clamp(MIN_SIZE.1, MAX_SIZE.1),
    )
}

fn window_size((width, height): (f32, f32)) -> Size<Pixels> {
    size(px(width + 2. * INSET), px(height + BAR_HEIGHT + INSET))
}

/// What a little window shows.
enum Page {
    Popup(PopupId),
    Url(String),
    /// A page that is open already, in a tab of another window.
    Moved(Entity<Webview>),
}

/// Where a little window opens, for a page of the size given.
enum Place {
    /// In the middle of the screen.
    Middle((f32, f32)),
    /// Over the browser window it came from, which is here.
    Over(Bounds<Pixels>, Option<DisplayId>, (f32, f32)),
    /// Just here: where a tab was let go, or where it was last time.
    At(WindowBounds, Option<DisplayId>),
}

/// A tab dragged out of its window: what it was there, to be again. Its page
/// is the window's.
struct Torn {
    tab: Tab,
    carried: Carried,
}

/// What a little window opens with.
struct Start {
    page: Page,
    place: Place,
    browser: Option<WindowHandle<BrowserWindow>>,
    private: Option<EphemeralStore>,
    profile: Option<String>,
    torn: Option<Torn>,
    /// Whether it comes to the front. One coming back with the rest of the
    /// session leaves that to the browser window.
    in_front: bool,
}

pub struct LittleWindow {
    webview: Entity<Webview>,
    /// The profile its page is in, which its tab has to keep.
    profile: Option<String>,
    /// The browser window it came from, where its links and its tab go.
    browser: Option<WindowHandle<BrowserWindow>>,
    /// Set if it came from a private window, which it stays part of.
    private: Option<EphemeralStore>,
    ask: Option<Ask>,
    /// Gone to a tab. The window is only waiting for the page to be out.
    moved: bool,
    /// The tab it holds, if it holds one.
    torn: Option<Torn>,
    /// Whether it is in the session: it holds a tab, and is not private.
    kept: bool,
    /// Where it is, for the session.
    placement: Option<Placement>,
    /// The save that is on its way.
    saving: Option<Task<()>>,
    _watching: [Subscription; 2],
}

fn open(start: Start, cx: &mut App) {
    let Start {
        page,
        place,
        browser,
        private,
        profile,
        torn,
        in_front,
    } = start;
    let windowed = |bounds| WindowBounds::Windowed(bounds);
    let (bounds, display_id) = match place {
        Place::Middle(page) => (
            windowed(Bounds::centered(None, window_size(page), cx)),
            None,
        ),
        Place::Over(around, display, page) => (
            windowed(Bounds::centered_at(around.center(), window_size(page))),
            display,
        ),
        Place::At(bounds, display) => (bounds, display),
    };
    let options = WindowOptions {
        window_bounds: Some(bounds),
        display_id,
        titlebar: Some(TitlebarOptions {
            title: Some(crate::brand::NAME.into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(13.))),
        }),
        // Above the browser window it came from, which is what a sign-in
        // window is waiting on, without getting lost behind it. A tab that
        // was dragged out is waited on by nothing, and would be in the way.
        kind: match torn {
            Some(_) => WindowKind::Normal,
            None => WindowKind::Floating,
        },
        window_background: WindowBackgroundAppearance::Blurred,
        window_min_size: Some(self::window_size(MIN_SIZE)),
        focus: in_front,
        ..Default::default()
    };
    let opened = cx.open_window(options, move |window, cx| {
        let webview = match page {
            Page::Popup(popup) => match adopted(popup, window, cx) {
                Some(webview) => webview,
                // Checked before opening, but the page can close its popup
                // while the window is being made. A panic here would abort
                // the whole browser from inside AppKit, so close the empty
                // window instead.
                None => {
                    log::warn!("a popup went away before its window was ready");
                    window.defer(cx, |window, _| window.remove_window());
                    cx.new(|cx| {
                        Webview::new(window, cx, BrowserWindow::page_options("about:blank"))
                    })
                }
            },
            Page::Url(url) => {
                let options = gpui_cef::WebviewOptions {
                    ephemeral: private.is_some(),
                    ephemeral_store: private.clone(),
                    profile: profile.as_deref().and_then(super::profiles::folder),
                    context_menu: Some(match private {
                        Some(_) => super::page_ui::private_context_menu,
                        None => super::page_ui::context_menu,
                    }),
                    corner_radius: PAGE_RADIUS,
                    ..BrowserWindow::page_options(&url)
                };
                cx.new(|cx| Webview::new(window, cx, options))
            }
            Page::Moved(webview) => {
                webview.update(cx, |page, cx| page.settle_in_window(window, cx));
                webview.read(cx).set_hidden(false);
                webview
            }
        };
        webview.update(cx, |page, cx| {
            page.set_corner_radius(px(PAGE_RADIUS));
            cx.notify();
        });
        let raise = in_front && torn.is_some();
        let little =
            cx.new(|cx| LittleWindow::new(webview, browser, private, profile, torn, window, cx));
        if raise {
            little.update(cx, |_, cx| LittleWindow::come_forward(window, cx));
        }
        little
    });
    if let Err(error) = opened {
        log::error!("could not open a little window: {error}");
    }
}

/// A link from another app, in a little window of its own.
pub(super) fn open_link(url: String, cx: &mut App) {
    open(
        Start {
            page: Page::Url(url),
            place: Place::Middle(LINK_SIZE),
            browser: None,
            private: None,
            profile: None,
            torn: None,
            in_front: true,
        },
        cx,
    );
}

/// Brings back the tabs that were out in little windows, where they were.
pub fn restore(saved: Vec<SavedLittle>, cx: &mut App) {
    for SavedLittle {
        tab: saved,
        placement,
    } in saved
    {
        let place = placement
            .and_then(|placement| session::place_for(placement, cx))
            .map_or(Place::Middle(LINK_SIZE), |(bounds, display)| {
                Place::At(bounds, Some(display))
            });
        let profile = saved.profile.flatten();
        let mut tab = Tab::unloaded(0, saved.url.clone(), saved.title, false);
        tab.name = saved.name;
        tab.last_used = saved.last_used;
        tab.profile = profile.clone();
        open(
            Start {
                page: Page::Url(saved.url),
                place,
                browser: None,
                private: None,
                profile,
                torn: Some(Torn {
                    tab,
                    carried: Carried::default(),
                }),
                in_front: false,
            },
            cx,
        );
    }
}

impl BrowserWindow {
    /// A small scripted popup stays small.
    pub(super) fn open_popup_window(
        &mut self,
        popup: PopupId,
        profile: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Webview::can_adopt(popup) {
            return;
        }
        let page_size = popup_size(Webview::popup_size(popup));
        self.open_little(Page::Popup(popup), page_size, profile, window, cx);
    }

    /// A shift-clicked link, in a little window over this one, as Arc's Peek
    /// has it. A popup keeps its opener; an address starts a fresh page.
    pub(super) fn open_peek(
        &mut self,
        popup: Option<PopupId>,
        url: &str,
        profile: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = match popup {
            Some(popup) if Webview::can_adopt(popup) => Page::Popup(popup),
            Some(_) => return,
            None => Page::Url(url.to_string()),
        };
        self.open_little(page, LINK_SIZE, profile, window, cx);
    }

    /// A little window centred on this one, private if this one is.
    fn open_little(
        &mut self,
        page: Page,
        page_size: (f32, f32),
        profile: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display = window.display(cx).map(|display| display.id());
        open(
            Start {
                page,
                place: Place::Over(window.bounds(), display, page_size),
                browser: window.window_handle().downcast(),
                private: self.links.private.clone(),
                profile,
                torn: None,
                in_front: true,
            },
            cx,
        );
    }

    /// A tab let go outside the window, in a little window of its own at
    /// `bounds`, page and all.
    pub(super) fn open_torn(
        &mut self,
        mut tab: Tab,
        carried: Carried,
        bounds: Bounds<Pixels>,
        display: Option<DisplayId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = match tab.webview.take() {
            Some(webview) => Page::Moved(webview),
            None => Page::Url(tab.url(cx)),
        };
        let least = window_size(MIN_SIZE);
        let bounds = Bounds::new(bounds.origin, bounds.size.max(&least));
        open(
            Start {
                page,
                place: Place::At(WindowBounds::Windowed(bounds), display),
                browser: window.window_handle().downcast(),
                private: self.links.private.clone(),
                profile: tab.profile.clone(),
                torn: Some(Torn { tab, carried }),
                in_front: true,
            },
            cx,
        );
    }

    /// Turns little windows for outside links on or off.
    pub(super) fn toggle_little_links(&mut self, cx: &mut Context<Self>) {
        let little = !crate::prefs::little_links();
        crate::prefs::set_little_links(little);
        self.show_toast(
            if little {
                "Links from other apps open in a little window"
            } else {
                "Links from other apps open in a tab"
            },
            cx,
        );
    }
}

impl LittleWindow {
    fn new(
        webview: Entity<Webview>,
        browser: Option<WindowHandle<BrowserWindow>>,
        private: Option<EphemeralStore>,
        profile: Option<String>,
        torn: Option<Torn>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.focus(&webview.focus_handle(cx), cx);
        let kept = torn.is_some() && private.is_none();
        if kept {
            cx.observe_window_bounds(window, |this, window, cx| {
                this.placement = Some(session::placement_of(window, cx));
                this.save_session_soon(cx);
            })
            .detach();
            let id = cx.entity_id();
            cx.on_release(move |this, cx| this.leave_session(id, cx))
                .detach();
        }
        let this = Self {
            _watching: [
                cx.subscribe_in(&webview, window, Self::on_page_event),
                cx.observe_in(&webview, window, Self::on_page_changed),
            ],
            webview,
            profile,
            browser,
            private,
            ask: None,
            moved: false,
            torn,
            kept,
            placement: Some(session::placement_of(window, cx)),
            saving: None,
        };
        this.save_session(cx);
        // Dev tool: ORBIT_DEV_TEAR_OFF=back puts a tab that was taken out of
        // its window back a while later, as the button would.
        if this.torn.is_some() && crate::dev::var("ORBIT_DEV_TEAR_OFF").as_deref() == Ok("back") {
            cx.spawn_in(window, async move |this, cx| {
                let wait = std::time::Duration::from_secs(8);
                cx.background_executor().timer(wait).await;
                this.update_in(cx, |this, window, cx| this.move_to_tab(None, window, cx))
                    .ok();
            })
            .detach();
        }
        this
    }

    /// Brings the window to the front once more, a moment after it opens. A
    /// tab is let go with the mouse still down in the window it left, and
    /// that window takes the front back as the drag ends: the new one would
    /// be left behind it, with only an edge showing.
    fn come_forward(window: &mut Window, cx: &mut Context<Self>) {
        if crate::dev::var("ORBIT_DEV_BACKGROUND").is_ok() {
            return;
        }
        cx.spawn_in(window, async move |_, cx| {
            for wait in [40, 160] {
                let wait = std::time::Duration::from_millis(wait);
                cx.background_executor().timer(wait).await;
                cx.update(|window, _| {
                    log::debug!(target: "input", "a little window comes forward again");
                    window.activate_window()
                })
                .ok();
            }
        })
        .detach();
    }

    /// One of the strip's buttons: an icon, dim when there is nothing for it
    /// to do.
    fn bar_button(
        id: &'static str,
        icon_name: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        let color = match enabled {
            true => colors().text_dim,
            false => colors().text_faint,
        };
        let button = div()
            .id(ElementId::Name(id.into()))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(28.))
            .rounded(px(8.))
            // A press on a button is not the start of dragging the window.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(icon(icon_name, rgba(color)));
        if !enabled {
            return button;
        }
        button
            .cursor_pointer()
            .hover(|style| style.bg(rgba(colors().glass_hover)))
            .active(|style| style.bg(rgba(colors().glass_active)))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
    }

    /// The tab this window holds, as the session keeps it.
    fn saved(&self, cx: &App) -> Option<SavedLittle> {
        let tab = &self.torn.as_ref()?.tab;
        let page = self.webview.read(cx);
        // A page that has yet to load has no address of its own.
        let url = Some(page.url()).filter(|url| !url.is_empty());
        let title = Some(page.title()).filter(|title| !title.is_empty());
        Some(SavedLittle {
            tab: SavedTab {
                url: url.unwrap_or_else(|| tab.url.clone()),
                title: title.unwrap_or_else(|| tab.title.clone()),
                name: tab.name.clone(),
                last_used: tab.last_used,
                profile: Some(self.profile.clone()),
            },
            placement: self.placement,
        })
    }

    /// Saves the tab, unless it has gone back to a window, which saves it
    /// from then on.
    pub(super) fn save_session(&self, cx: &mut Context<Self>) {
        if !self.kept || self.moved {
            return;
        }
        if let Some(saved) = self.saved(cx) {
            session::store_little(cx.entity_id(), saved, cx);
        }
    }

    /// Saves in a moment: a window being dragged moves many times a second.
    fn save_session_soon(&mut self, cx: &mut Context<Self>) {
        if !self.kept || self.moved || self.saving.is_some() {
            return;
        }
        self.saving = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(session::SAVE_DELAY).await;
            this.update(cx, |this, cx| {
                this.saving = None;
                this.save_session(cx);
            })
            .ok();
        }));
    }

    /// The window is closing, and its tab leaves the session. Closed by the
    /// user rather than put back in a window, the page goes to the archive
    /// like any tab of a window that is closed.
    fn leave_session(&mut self, id: gpui::EntityId, cx: &mut App) {
        let closed = session::forget_little(id, cx);
        if let (true, false, Some(saved)) = (closed, self.moved, self.saved(cx)) {
            let now = crate::session::unix_now();
            crate::archive::add(vec![(saved.tab.url, saved.tab.title)], now);
        }
    }

    fn on_page_changed(
        &mut self,
        webview: Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = webview.read(cx);
        if !page.page_requests().is_empty() || !page.permission_requests().is_empty() {
            self.move_to_tab(None, window, cx);
        }
        self.save_session_soon(cx);
        cx.notify();
    }

    fn on_page_event(
        &mut self,
        webview: &Entity<Webview>,
        event: &WebviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WebviewEvent::Message(message) => {
                if !self.moved && page_events::wants_a_tab(webview, message, cx) {
                    self.move_to_tab(Some(message.clone()), window, cx);
                }
            }
            WebviewEvent::CloseRequested => window.remove_window(),
            WebviewEvent::OpenUrl { url, disposition } => {
                let (url, disposition) = (url.clone(), *disposition);
                let profile = self.profile.clone();
                self.with_browser(cx, move |browser, window, cx| {
                    browser.open_from(NO_TAB, profile, &url, disposition, window, cx)
                });
            }
            WebviewEvent::PopupOpened {
                popup,
                url,
                disposition,
            } => {
                let (popup, url) = (*popup, url.clone());
                // Popups of popups go to tabs: the window they would float
                // over is on its way out, more often than not.
                let disposition = match disposition {
                    Disposition::Popup => Disposition::ForegroundTab,
                    other => *other,
                };
                let profile = self.profile.clone();
                self.with_browser(cx, move |browser, window, cx| {
                    browser.adopt_from(NO_TAB, profile, popup, &url, disposition, window, cx)
                });
            }
            WebviewEvent::ContextCommand { command, target } => {
                let (command, target) = (*command, target.clone());
                let page = Some(webview.clone());
                self.with_browser(cx, move |browser, window, cx| {
                    browser.on_context_command(NO_TAB, page, command, &target, window, cx)
                });
            }
            WebviewEvent::ExternalUrl {
                url,
                frame_url,
                user_gesture,
                main_frame,
            } => {
                let page_url = webview.read(cx).url();
                let (gesture, main) = (*user_gesture, *main_frame);
                match external::consider(url, &page_url, frame_url, gesture, main, cx) {
                    Considered::Ask(ask) => {
                        self.ask = Some(ask);
                        cx.notify();
                    }
                    Considered::Done | Considered::NoApp(_) => {}
                }
            }
            _ => {}
        }
    }

    /// The browser window this one belongs with. One always comes up: the
    /// one it came from, the frontmost, or a new one. A private page only
    /// ever goes to its own kind.
    fn browser_window(&self, cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
        self.browser
            .filter(|browser| browser.read(cx).is_ok())
            .or_else(|| {
                self.private
                    .is_none()
                    .then(|| frontmost_window(cx).or_else(|| super::links::bring_back(cx)))
                    .flatten()
            })
            .or_else(|| {
                let start = WindowStart::private_with(self.private.clone());
                crate::open_window(start, cx)
            })
    }

    fn with_browser(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut BrowserWindow, &mut Window, &mut Context<BrowserWindow>),
    ) {
        if let Some(browser) = self.browser_window(cx) {
            browser
                .update(cx, |browser, window, cx| f(browser, window, cx))
                .ok();
        }
    }

    /// Takes the page out of here into a full tab, and hands the tab
    /// `message`, if the page said something that took one.
    fn move_to_tab(
        &mut self,
        message: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::replace(&mut self.moved, true) {
            return;
        }
        let webview = self.webview.clone();
        let url = webview.read(cx).url();
        let profile = self.profile.clone();
        let torn = self.torn.take();
        if self.kept {
            session::forget_little(cx.entity_id(), cx);
        }
        self.with_browser(cx, {
            let webview = webview.clone();
            move |browser, window, cx| {
                let tab = match torn {
                    // The tab it was, where its page has got to since.
                    Some(Torn { mut tab, carried }) => {
                        if !url.is_empty() {
                            tab.url = url;
                        }
                        tab.webview = Some(webview);
                        browser.take_tab(tab, carried, window, cx)
                    }
                    None => browser.take_page(webview, url, profile, window, cx),
                };
                window.activate_window();
                if let Some(message) = message {
                    browser.on_page_message(tab, &message, window, cx);
                }
            }
        });
        if let Some(handle) = window.window_handle().downcast::<LittleWindow>() {
            BrowserWindow::close_after_move(handle, Some(webview), cx);
        }
        cx.notify();
    }

    fn edit(&self, command: EditCommand, cx: &App) {
        self.webview.read(cx).edit(command);
    }
}

/// Not a tab of any window: its links go to the top of Today.
const NO_TAB: u64 = u64::MAX;

impl Render for LittleWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.webview.read(cx);
        let url = page.url();
        let (can_go_back, can_go_forward) = (page.can_go_back(), page.can_go_forward());
        // A tab that is here to stay gets around as it did in its window. A
        // page passing through has the keys for it, and less to say.
        let nav = self.torn.is_some().then(|| {
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.))
                .child(Self::bar_button(
                    "little-back",
                    "arrow-left",
                    can_go_back,
                    cx,
                    |this, _, cx| this.webview.read(cx).go_back(),
                ))
                .child(Self::bar_button(
                    "little-forward",
                    "arrow-right",
                    can_go_forward,
                    cx,
                    |this, _, cx| this.webview.read(cx).go_forward(),
                ))
                .child(Self::bar_button(
                    "little-reload",
                    "arrow-clockwise",
                    true,
                    cx,
                    |this, _, cx| this.webview.read(cx).reload(),
                ))
        });
        // Only the address, never the page's own title: this is the one
        // thing that says who is asking for a password.
        let address = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .child(icon(
                if url.starts_with("https:") {
                    "lock"
                } else {
                    "world"
                },
                rgba(colors().text_dim),
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(rgba(colors().text))
                    .child(SharedString::from(display_host(&url))),
            );
        // The way back into a browser window, in words: an icon alone did
        // not say where the page would go.
        let to_tab = div()
            .id(ElementId::Name("little-to-tab".into()))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.))
            .h(px(28.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(rgba(colors().glass_hover))
            .text_sm()
            .text_color(rgba(colors().text))
            .cursor_pointer()
            .hover(|style| style.bg(rgba(colors().glass_active)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.move_to_tab(None, window, cx)))
            .child(icon("external-link", rgba(colors().text_dim)))
            .child(match self.torn {
                Some(_) => "Back to Tabs",
                None => "Open as Tab",
            });
        let bar = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .h(px(BAR_HEIGHT))
            .pl(px(TRAFFIC_LIGHTS_ROOM))
            .pr(px(INSET))
            .on_mouse_down(MouseButton::Left, window_drag_handle)
            .children(nav)
            .child(address)
            .child(to_tab);
        let keep = self.private.is_none();
        let entity = cx.entity().downgrade();
        let ask = self.ask.as_ref().map(|ask| {
            div().flex_shrink_0().px_2().child(external::render_ask(
                ask,
                move |open, cx: &mut App| {
                    entity
                        .update(cx, |this, cx| {
                            if let Some(ask) = this.ask.take() {
                                ask.answer(open, keep, cx);
                            }
                            cx.notify();
                        })
                        .ok();
                },
            ))
        });
        floating_glass()
            .id("little-window")
            .size_full()
            .flex()
            .flex_col()
            .text_color(rgba(colors().text))
            .on_action(cx.listener(|_, _: &CloseTab, window, _| window.remove_window()))
            .on_action(cx.listener(|this, _: &Reload, _, cx| this.webview.read(cx).reload()))
            .on_action(cx.listener(|this, _: &Back, _, cx| this.webview.read(cx).go_back()))
            .on_action(cx.listener(|this, _: &Forward, _, cx| this.webview.read(cx).go_forward()))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.edit(EditCommand::Undo, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.edit(EditCommand::Redo, cx)))
            .on_action(cx.listener(|this, _: &Cut, _, cx| this.edit(EditCommand::Cut, cx)))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.edit(EditCommand::Copy, cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.edit(EditCommand::Paste, cx)))
            .on_action(
                cx.listener(|this, _: &SelectAll, _, cx| this.edit(EditCommand::SelectAll, cx)),
            )
            .child(bar)
            .children(ask)
            // Not while moving: laid out here it would move back in.
            .when(!self.moved, |root| {
                root.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .px(px(INSET))
                        .pb(px(INSET))
                        .child(self.webview.clone()),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_popup_gets_the_size_it_asked_for() {
        assert_eq!(popup_size(Some((500, 600))), (500., 600.));
    }

    #[test]
    fn a_popup_that_did_not_ask_gets_the_usual_size() {
        assert_eq!(popup_size(None), USUAL_SIZE);
    }

    #[test]
    fn a_page_cannot_make_its_window_huge_or_vanish() {
        assert_eq!(popup_size(Some((100_000, 100_000))), MAX_SIZE);
        assert_eq!(popup_size(Some((-5, 0))), MIN_SIZE);
    }
}
