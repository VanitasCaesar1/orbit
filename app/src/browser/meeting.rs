//! Calls, the way Arc handles them.
//!
//! - A site that wants something of the browser asks in a strip above the page:
//!   a device, its location, notifications and so on. The answer is remembered
//!   for that site (`site_settings`), except for sharing the screen, which is
//!   asked every time.
//! - A tab that is capturing the camera or microphone shows it in its row.
//! - Leaving a call's tab, for another tab or another space, pops the call
//!   out of the browser into a small window of its own that floats above
//!   every app and can be dragged anywhere: the page itself, shrunk, with
//!   buttons for the microphone, the camera, going back to the tab, and
//!   hanging up.
//!
//! The microphone and camera buttons press the call page's own buttons,
//! found by their labels, so they follow Meet, Zoom and Teams as long as
//! those keep labelling them; the state they show is read back the same way.

use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use gpui::{
    div, point, prelude::*, px, rgb, rgba, size, AnyElement, App, Bounds, Context, ElementId,
    Entity, MouseButton, Role, SharedString, Subscription, Task, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use gpui_cef::{MediaPermissions, PermissionRequest, Webview, WebviewEvent};
use serde_json::{Map, Value};

use super::{BrowserWindow, Tab};
use crate::{
    site_settings::{self, Verdict},
    style::*,
    url::{display_host, host_range},
};

/// Marks a recording or a hang-up button.
const CALL_RED: u32 = 0xff6b6b;
/// What the call page's state reports start with, among its messages.
const STATE_PREFIX: &str = "orbit-call:";
/// How often the call window reads the call page's buttons back.
const STATE_POLL: Duration = Duration::from_secs(2);
/// How long Allow ignores clicks after its strip appears. A page can ask for a
/// double-click and put the strip under the second one. The extension install
/// prompt waits as long.
const ALLOW_DELAY: Duration = Duration::from_millis(500);
/// The call window's size: a 16:9 picture over a row of controls.
const CALL_WINDOW_WIDTH: f32 = 340.;
const CALL_PICTURE_HEIGHT: f32 = (CALL_WINDOW_WIDTH - 2. * CALL_WINDOW_PADDING) * 9. / 16.;
const CALL_WINDOW_PADDING: f32 = 6.;
const CALL_ROW_HEIGHT: f32 = 28.;
/// The narrowest a popped-out page is laid out, in CSS pixels. A call page
/// squeezed into the call window as is would scroll, so it is zoomed out
/// until it has this much room, and drawn smaller instead.
const CALL_LAYOUT_WIDTH: f32 = 600.;
/// The smallest the call window can be made.
const CALL_WINDOW_MIN_WIDTH: f32 = 240.;
/// How far the call window starts from the screen's bottom right corner.
const CALL_WINDOW_MARGIN: f32 = 24.;

/// One window's calls.
#[derive(Default)]
pub(super) struct Calls {
    /// What each call page's own buttons say, by tab.
    controls: HashMap<u64, Controls>,
    /// The call shown live in the call window, and its tab.
    shown: Option<(u64, Entity<Webview>)>,
    /// The call window, while a call is popped out.
    window: Option<WindowHandle<CallWindow>>,
    /// The shown call's zoom before it popped out, to put back when it
    /// returns, and the zoom it has in the call window.
    zoom: Option<(f64, f64)>,
    /// Reads the shown call's buttons back while the call window is up.
    poll: Option<Task<()>>,
    /// When each request on show, by tab and id, first appeared.
    prompts_seen: RefCell<HashMap<(u64, u64), Instant>>,
}

impl Calls {
    fn saw_prompt(&self, tab: u64, request: u64) {
        let mut seen = self.prompts_seen.borrow_mut();
        seen.entry((tab, request)).or_insert_with(Instant::now);
    }
}

/// Whether a strip that appeared at `seen` has been up long enough to allow.
/// Any question a page can bring up under the user's click or keystroke asks
/// this before taking a yes.
pub(super) fn allow_is_ready(seen: Option<Instant>, now: Instant) -> bool {
    seen.is_some_and(|seen| now.duration_since(seen) >= ALLOW_DELAY)
}

/// The popped-out call: a borderless window floating above every app, with
/// the call's page and its controls. What it shows lives in the browser
/// window's `Calls`; this only draws it.
pub(super) struct CallWindow {
    browser: WeakEntity<BrowserWindow>,
    browser_window: WindowHandle<BrowserWindow>,
    _observe: Subscription,
}

/// Whether the microphone and camera are on, as the call page shows them.
/// `None` when the page has no button that says.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Controls {
    microphone: Option<bool>,
    camera: Option<bool>,
}

#[derive(Clone, Copy)]
enum Control {
    Microphone,
    Camera,
}

impl BrowserWindow {
    /// Follows a new webview's device requests and call state.
    pub(super) fn watch_calls(tab_id: u64, webview: &Entity<Webview>, cx: &mut Context<Self>) {
        cx.observe(webview, |this, webview, cx| {
            let page = webview.read(cx);
            // Chromium keeps zoom per site, for good: a call that popped out
            // and never came back (the app quit) left its site zoomed out.
            if this.calls.shown.is_none() {
                let owed = owed_host(&page.url(), this.is_private());
                if let Some(zoom) = owed.and_then(|host| settle_zoom(&host)) {
                    page.set_zoom_factor(zoom);
                }
            }
            // A site that has been answered before is not asked again.
            for request in page.permission_requests() {
                let verdict = site_settings::verdict(&request.origin, &request.wants);
                let verdict = if this.is_private() {
                    site_settings::in_private(verdict)
                } else {
                    verdict
                };
                let allow = match verdict {
                    Verdict::Allow => true,
                    Verdict::Block => false,
                    Verdict::Ask => continue,
                };
                log::debug!("answering {} as remembered: {allow}", request.origin);
                page.answer_permission(request.id, allow);
            }
        })
        .detach();
        cx.subscribe(webview, move |this, _, event: &WebviewEvent, cx| {
            let WebviewEvent::Message(message) = event else {
                return;
            };
            let Some(state) = message.strip_prefix(STATE_PREFIX) else {
                return;
            };
            // Posted by the page, so only ever trusted for what it shows.
            let Ok(state) = serde_json::from_str::<Value>(state) else {
                return;
            };
            let controls = Controls {
                microphone: state.get("mic").and_then(Value::as_bool),
                camera: state.get("cam").and_then(Value::as_bool),
            };
            if this.calls.controls.insert(tab_id, controls) != Some(controls) {
                cx.notify();
            }
        })
        .detach();
    }

    /// Dev tool: ORBIT_DEV_CALL=<url> opens that page, allows whatever
    /// devices it asks for, then after a few seconds opens another tab, so
    /// the call pops out. Pair it with GPUI_CEF_FAKE_MEDIA=1
    /// to use a synthetic camera and microphone instead of the real ones.
    pub(super) fn dev_call(window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Ok(url) = crate::dev::var("ORBIT_DEV_CALL") else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update_in(cx, |this, window, cx| this.open_tab(url, window, cx))
                .ok();
            for _ in 0..40 {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                this.update(cx, |this, cx| {
                    if let Some(page) = this.active_webview() {
                        let page = page.read(cx);
                        for request in page.permission_requests() {
                            log::debug!("dev: allowing {:?} for {}", request.wants, request.origin);
                            page.answer_permission(request.id, true);
                        }
                    }
                })
                .ok();
            }
            this.update_in(cx, |this, window, cx| {
                this.open_tab("https://example.com/".into(), window, cx)
            })
            .ok();
        })
        .detach();
    }

    /// The tab most recently used that is in a call, other than the one
    /// showing. Any space's.
    fn background_call(&self, cx: &App) -> Option<(u64, Entity<Webview>)> {
        let in_call = |tab: &Tab| {
            tab.webview
                .clone()
                .filter(|webview| webview.read(cx).media_access().any())
                .map(|webview| (tab.id, webview))
        };
        let tabs = || self.all_tabs();
        let by_recency = self
            .recent
            .iter()
            .filter_map(|id| tabs().find(|tab| tab.id == *id));
        by_recency
            .chain(tabs())
            .filter(|tab| Some(tab.id) != self.active)
            .find_map(in_call)
    }

    /// Picks the call to pop out, if any, and opens, fills or closes the
    /// call window to match. Runs on every render of the browser window.
    pub(super) fn sync_call_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Nothing floats over a first run: a call in a tab behind it pops
        // out once the browser is open.
        if self.is_onboarding() {
            return;
        }
        let wanted = self.background_call(cx);
        let shown_id = self.calls.shown.as_ref().map(|(id, _)| *id);
        if wanted.as_ref().map(|(id, _)| *id) == shown_id {
            return;
        }
        let active = self.active_webview();
        let leaving = self.calls.shown.take().map(|(_, webview)| webview);
        if let Some(webview) = &leaving {
            // Back into this window: the call window may close, and a page
            // still in a closed window would go with it.
            webview.read(cx).move_to_window(window);
            webview.read(cx).eval(SHOW_SCROLLBARS);
        }
        let restore_zoom = self.calls.zoom.take().map(|(before, _)| before);
        let private = self.is_private();
        if let Some(webview) = wanted.as_ref().map(|(_, webview)| webview) {
            let page = webview.read(cx);
            let before = page.zoom_factor();
            self.calls.zoom = Some((before, before));
            if let Some(host) = owed_host(&page.url(), private) {
                owe_zoom(&host, before);
            }
        }
        let hide = leaving
            .as_ref()
            .cloned()
            .filter(|webview| Some(webview) != active.as_ref());
        let show = wanted.as_ref().map(|(_, webview)| webview.clone());
        let zoom_back = leaving.clone().zip(restore_zoom);
        // Not from inside rendering: CEF may run the message loop.
        cx.defer(move |cx| {
            if let Some((webview, zoom)) = zoom_back {
                let page = webview.read(cx);
                page.set_zoom_factor(zoom);
                if let Some(host) = owed_host(&page.url(), private) {
                    settle_zoom(&host);
                }
            }
            if let Some(webview) = hide {
                webview.read(cx).set_hidden(true);
            }
            if let Some(webview) = show {
                webview.read(cx).set_hidden(false);
            }
        });
        self.calls.poll = wanted.as_ref().map(|(_, webview)| {
            let webview = webview.downgrade();
            cx.spawn(async move |_, cx| loop {
                let alive = webview
                    .update(cx, |webview, _| {
                        webview.eval(&controls_script(None));
                        // Again each time: the page may have navigated.
                        webview.eval(HIDE_SCROLLBARS);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor().timer(STATE_POLL).await;
            })
        });
        self.calls.shown = wanted;

        match (self.calls.shown.is_some(), self.calls.window) {
            (true, None) => self.open_call_window(window, cx),
            (false, Some(handle)) => {
                self.calls.window = None;
                Self::close_after_move(handle, leaving, cx);
            }
            // Another call takes the window's place: it lays itself out
            // there, and the one before is back in this window already.
            (true, Some(handle)) => {
                handle.update(cx, |_, _, cx| cx.notify()).ok();
            }
            (false, None) => {}
        }
    }

    /// Pops the shown call out into a window of its own, at the bottom right
    /// of this window's screen.
    fn open_call_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browser_window) = window.window_handle().downcast::<BrowserWindow>() else {
            return;
        };
        let browser = cx.entity().downgrade();
        let display = window.display(cx);
        let screen = display
            .as_ref()
            .map(|display| display.visible_bounds())
            .unwrap_or(window.bounds());
        let window_size = size(
            px(CALL_WINDOW_WIDTH),
            px(CALL_PICTURE_HEIGHT + CALL_ROW_HEIGHT + 3. * CALL_WINDOW_PADDING + 2.),
        );
        let origin = point(
            screen.origin.x + screen.size.width - window_size.width - px(CALL_WINDOW_MARGIN),
            screen.origin.y + screen.size.height - window_size.height - px(CALL_WINDOW_MARGIN),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin,
                size: window_size,
            })),
            titlebar: None,
            // Keeps the browser window key: the call should not take the
            // keyboard from whatever the user moved on to.
            focus: false,
            show: true,
            // Above every app's windows, on every desktop, like Arc's.
            kind: WindowKind::PopUp,
            is_movable: true,
            is_resizable: true,
            window_min_size: Some(size(
                px(CALL_WINDOW_MIN_WIDTH),
                px(CALL_WINDOW_MIN_WIDTH * 9. / 16. + CALL_ROW_HEIGHT + 3. * CALL_WINDOW_PADDING),
            )),
            is_minimizable: false,
            display_id: display.map(|display| display.id()),
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        // Opening a window from inside this one's render is not allowed.
        cx.defer(move |cx| {
            let Some(observed) = browser.upgrade() else {
                return;
            };
            let opened = cx.open_window(options, |window, cx| {
                crate::window_chrome::make_resizable(window);
                // A resizable window gets its traffic lights back.
                crate::window_chrome::set_traffic_lights_hidden(window, true);
                cx.new(|cx| CallWindow {
                    _observe: cx.observe(&observed, |_, _, cx| cx.notify()),
                    browser,
                    browser_window,
                })
            });
            match opened {
                Ok(handle) => {
                    let still_wanted = browser_window
                        .update(cx, |this, _, _| {
                            let wanted = this.calls.shown.is_some() && this.calls.window.is_none();
                            if wanted {
                                this.calls.window = Some(handle);
                            }
                            wanted
                        })
                        .unwrap_or(false);
                    if !still_wanted {
                        Self::close_after_move(handle, None, cx);
                    }
                }
                Err(error) => log::error!("could not pop the call out: {error}"),
            }
        });
    }

    /// Closes a window once `page`, which it showed, has moved out of it. A
    /// page left in a closed window would go with it.
    pub(super) fn close_after_move<V: 'static + Render>(
        handle: WindowHandle<V>,
        page: Option<Entity<Webview>>,
        cx: &mut App,
    ) {
        cx.spawn(async move |cx| {
            // The pump moves the page within a tick or two; give up waiting
            // after a second rather than leave the window up for good.
            for _ in 0..60 {
                let moving = page
                    .as_ref()
                    .map(|page| page.read_with(cx, |page, _| page.is_moving()))
                    .unwrap_or(false);
                if !moving {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
            handle
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        })
        .detach();
    }
    fn press_control(&mut self, tab_id: u64, control: Control, cx: &mut Context<Self>) {
        let webview = self
            .calls
            .shown
            .as_ref()
            .filter(|(id, _)| *id == tab_id)
            .map(|(_, webview)| webview.clone());
        if let Some(webview) = webview {
            webview.read(cx).eval(&controls_script(Some(control)));
        }
    }

    /// Shows the call's tab in this window and brings the window forward.
    fn return_to_call(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        window.activate_window();
        self.activate(id, window, cx);
    }

    /// A small mark on a tab's row while it uses the camera or microphone.
    pub(super) fn render_call_indicator(tab: &Tab, cx: &App) -> Option<AnyElement> {
        let access = tab.webview.as_ref()?.read(cx).media_access();
        let name = if access.camera {
            "video"
        } else if access.microphone {
            "microphone"
        } else {
            return None;
        };
        Some(icon(name, rgb(CALL_RED)).into_any_element())
    }

    /// The active page's oldest permission request, as a strip above it. None
    /// while nothing is asked.
    pub(super) fn render_permission_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tab = self.active?;
        let request = self
            .active_webview()?
            .read(cx)
            .permission_requests()
            .into_iter()
            .next()?;
        self.calls.saw_prompt(tab, request.id);
        let browser = cx.entity().downgrade();
        let answer = move |request, allow, cx: &mut App| {
            browser
                .update(cx, |this, cx| this.answer_request(tab, request, allow, cx))
                .ok();
        };
        Some(Self::render_request(&request, false, answer).into_any_element())
    }

    /// One request: who asks for what, and Block / Allow, which call
    /// `answer` with the request's id. `compact` fits it in the call window.
    fn render_request(
        request: &PermissionRequest,
        compact: bool,
        answer: impl Fn(u64, bool, &mut App) + Clone + 'static,
    ) -> AnyElement {
        let id = request.id;
        let wants = request.wants;
        let host = display_host(&request.origin);
        let button = |label: &'static str, allow: bool| {
            let answer = answer.clone();
            super::notice::button(
                ElementId::NamedInteger(if allow { "allow" } else { "block" }.into(), id),
                label,
                allow,
            )
            .on_click(move |_, _, cx| answer(id, allow, cx))
        };
        let name = ElementId::NamedInteger("permission".into(), id);
        let message = SharedString::from(format!("{host} wants to {}", describe(&wants)));
        if compact {
            return div()
                .id(name)
                .flex()
                .flex_col()
                .gap(px(6.))
                .px_1()
                .child(
                    div()
                        .id("permission-message")
                        .role(Role::Label)
                        .aria_label(message.clone())
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(rgba(colors().text))
                        .child(message),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .gap_1()
                        .child(button("Block", false))
                        .child(button("Allow", true)),
                )
                .into_any_element();
        }
        super::notice::card(
            name,
            request_icon(&wants),
            super::notice::text(message, None),
            vec![
                button("Block", false).into_any_element(),
                button("Allow", true).into_any_element(),
            ],
        )
        .into_any_element()
    }

    fn answer_request(&mut self, tab_id: u64, request: u64, allow: bool, cx: &mut Context<Self>) {
        let key = (tab_id, request);
        let seen = self.calls.prompts_seen.borrow().get(&key).copied();
        if allow && !allow_is_ready(seen, Instant::now()) {
            return;
        }
        self.calls.prompts_seen.borrow_mut().remove(&key);
        let Some(webview) = self.tab_mut(tab_id).and_then(|tab| tab.webview.clone()) else {
            return;
        };
        let page = webview.read(cx);
        let asked = page
            .permission_requests()
            .into_iter()
            .find(|pending| pending.id == request);
        if let Some(asked) = asked.as_ref().filter(|_| !self.is_private()) {
            site_settings::remember(&asked.origin, &asked.wants, allow);
        }
        page.answer_permission(request, allow);
        if let Some(asked) = asked {
            if asked.wants.notifications {
                self.on_notifications_answered(tab_id, &asked.origin, allow, cx);
            }
            if asked.wants.screen && allow {
                self.on_screen_allowed(tab_id, cx);
            }
        }
        cx.notify();
    }
}

impl CallWindow {
    /// Runs `f` on the browser window this call belongs to.
    fn with_browser(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut BrowserWindow, &mut Window, &mut Context<BrowserWindow>),
    ) {
        self.browser_window
            .update(cx, |browser, window, cx| f(browser, window, cx))
            .ok();
    }

    fn control_button(
        &self,
        id: u64,
        control: Control,
        on: Option<bool>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (on_icon, off_icon, name) = match control {
            Control::Microphone => ("microphone", "microphone-off", "call-mic"),
            Control::Camera => ("video", "video-off", "call-camera"),
        };
        let off = on == Some(false);
        call_button(ElementId::NamedInteger(name.into(), id))
            .when(off, |button| button.bg(rgba(0xff6b6b33)))
            .hover(|style| style.bg(rgba(colors().glass_hover)))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.with_browser(cx, |browser, _, cx| browser.press_control(id, control, cx));
            }))
            .child(icon(
                if off { off_icon } else { on_icon },
                if off {
                    rgb(CALL_RED)
                } else {
                    rgba(colors().text_dim)
                },
            ))
    }
}

impl Render for CallWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = floating_glass()
            .id("call-window")
            .size_full()
            .flex()
            .flex_col()
            .gap(px(CALL_WINDOW_PADDING))
            .p(px(CALL_WINDOW_PADDING))
            .rounded(px(14.))
            .overflow_hidden()
            // Everywhere that is not a button or the page drags the window.
            .on_mouse_down(MouseButton::Left, window_drag_handle);
        let Some(browser) = self.browser.upgrade() else {
            return root;
        };
        let shown = {
            let browser = browser.read(cx);
            browser.calls.shown.clone().and_then(|(id, webview)| {
                let tab = browser.all_tabs().find(|tab| tab.id == id)?;
                let controls = browser.calls.controls.get(&id).copied();
                let zoom = browser.calls.zoom.map_or(1., |(_, zoom)| zoom);
                Some((
                    id,
                    webview,
                    SharedString::from(tab.title(cx)),
                    BrowserWindow::render_tab_icon(tab, rgba(colors().text_dim).into()),
                    controls.unwrap_or_default(),
                    zoom,
                ))
            })
        };
        // Only the call shown now: a call that just ended or went back to its
        // tab must not be laid out here again, or it would move back in.
        let Some((id, webview, title, tab_icon, controls, zoom)) = shown else {
            return root;
        };
        let picture_width = f32::from(window.viewport_size().width) - 2. * CALL_WINDOW_PADDING;
        let wanted_zoom = f64::from((picture_width / CALL_LAYOUT_WIDTH).min(1.));
        if (wanted_zoom - zoom).abs() > 0.01 {
            let webview = webview.clone();
            // Not from inside rendering: CEF may run the message loop.
            cx.defer(move |cx| {
                let still_shown = browser.update(cx, |browser, _| {
                    let shown = browser.calls.shown.as_ref().map(|(shown, _)| *shown);
                    let zoom = browser.calls.zoom.as_mut().filter(|_| shown == Some(id));
                    zoom.map(|(_, zoom)| *zoom = wanted_zoom).is_some()
                });
                if still_shown {
                    webview.read(cx).set_zoom_factor(wanted_zoom);
                }
            });
        }
        let access = webview.read(cx).media_access();
        let request = webview.read(cx).permission_requests().into_iter().next();
        let browser_window = self.browser_window;
        let request = request.map(|request| {
            if let Some(browser) = self.browser.upgrade() {
                browser.read(cx).calls.saw_prompt(id, request.id);
            }
            BrowserWindow::render_request(&request, true, move |request, allow, cx| {
                browser_window
                    .update(cx, |browser, _, cx| {
                        browser.answer_request(id, request, allow, cx)
                    })
                    .ok();
            })
        });

        root.child(
            div()
                .flex_1()
                .min_h_0()
                .rounded(px(8.))
                .overflow_hidden()
                .child(webview),
        )
        .children(request)
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.))
                .h(px(CALL_ROW_HEIGHT))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .px_1()
                        .child(tab_icon)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgba(colors().text))
                                .child(title),
                        ),
                )
                .when(access.microphone, |row| {
                    row.child(self.control_button(id, Control::Microphone, controls.microphone, cx))
                })
                .when(access.camera, |row| {
                    row.child(self.control_button(id, Control::Camera, controls.camera, cx))
                })
                .child(
                    call_button(ElementId::NamedInteger("call-return".into(), id))
                        .hover(|style| style.bg(rgba(colors().glass_hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.with_browser(cx, |browser, window, cx| {
                                browser.return_to_call(id, window, cx)
                            });
                        }))
                        .child(icon("arrow-left", rgba(colors().text_dim))),
                )
                .child(
                    call_button(ElementId::NamedInteger("call-leave".into(), id))
                        .bg(rgba(0xff6b6b2e))
                        .hover(|style| style.bg(rgba(0xff6b6b4d)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.with_browser(cx, |browser, window, cx| {
                                browser.close_tab(id, window, cx)
                            });
                        }))
                        .child(icon("phone-off", rgb(CALL_RED))),
                ),
        )
    }
}

/// A square button in the call window's row. It never starts a drag.
fn call_button(id: ElementId) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(CALL_ROW_HEIGHT))
        .rounded(px(8.))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// What a site is asking to do, to follow "example.com wants to".
fn describe(wants: &MediaPermissions) -> String {
    if wants.screen {
        return "share your entire screen".into();
    }
    let devices = match (wants.camera, wants.microphone) {
        (true, true) => Some("use your camera and microphone"),
        (true, false) => Some("use your camera"),
        (false, true) => Some("use your microphone"),
        (false, false) => None,
    };
    let asks: Vec<&str> = devices
        .into_iter()
        .chain(wants.location.then_some("know your location"))
        .chain(wants.notifications.then_some("show notifications"))
        .chain(wants.clipboard.then_some("read your clipboard"))
        .chain(wants.other)
        .collect();
    match asks.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => "do something it did not name".into(),
    }
}

fn request_icon(wants: &MediaPermissions) -> &'static str {
    if wants.screen {
        "screen-share"
    } else if wants.camera {
        "video"
    } else if wants.microphone {
        "microphone"
    } else if wants.location {
        "map-pin"
    } else if wants.notifications {
        "bell"
    } else if wants.clipboard {
        "clipboard"
    } else {
        "world"
    }
}

/// Hides the popped-out page's scrollbars: the call window has no room for
/// them, and the page is zoomed to fit anyway. [`SHOW_SCROLLBARS`] undoes it.
const HIDE_SCROLLBARS: &str = r#"(() => {
  if (document.getElementById('orbit-call-window')) return;
  const style = document.createElement('style');
  style.id = 'orbit-call-window';
  style.textContent = '* { scrollbar-width: none !important; }';
  (document.head || document.documentElement).appendChild(style);
})()"#;
const SHOW_SCROLLBARS: &str = "document.getElementById('orbit-call-window')?.remove()";

/// JavaScript that finds the call page's microphone and camera buttons,
/// presses one first if asked, and reports whether each is on.
fn controls_script(press: Option<Control>) -> String {
    let press = match press {
        Some(Control::Microphone) => "mic",
        Some(Control::Camera) => "cam",
        None => "",
    };
    let report = gpui_cef::post_message_script(&format!(
        "{STATE_PREFIX:?} + JSON.stringify({{ mic: on(pick('mic')), cam: on(pick('cam')) }})"
    ));
    format!(
        r#"(() => {{
  const label = b => [b.getAttribute('aria-label'), b.getAttribute('data-tooltip'), b.title]
    .filter(Boolean).join(' ').toLowerCase();
  const pick = kind => {{
    const words = kind === 'mic' ? /microphone|\bmic\b|\b(un)?mute\b/ : /camera|\bvideo\b/;
    const other = /setting|option|more|effect|background|share|present|layout|everyone|\ball\b/;
    const found = [...document.querySelectorAll('button, [role="button"]')]
      .filter(b => b.getClientRects().length && words.test(label(b)) && !other.test(label(b)));
    return found.find(b => b.hasAttribute('data-is-muted')) || found[0];
  }};
  const on = b => {{
    if (!b) return null;
    const muted = b.getAttribute('data-is-muted');
    if (muted !== null) return muted !== 'true';
    const text = label(b);
    if (/^(turn on|unmute|start|enable)/.test(text)) return false;
    if (/^(turn off|mute|stop|disable)/.test(text)) return true;
    return null;
  }};
  const press = {press:?};
  if (press) {{ const b = pick(press); if (b) b.click(); }}
  setTimeout(() => {report}, press ? 400 : 0);
}})()"#
    )
}

/// What the user answered when `origin` asked to show notifications, if it
/// has.
pub(super) fn notifications_allowed(origin: &str) -> Option<bool> {
    match site_settings::verdict(origin, &asking_to_notify()) {
        site_settings::Verdict::Allow => Some(true),
        site_settings::Verdict::Block => Some(false),
        site_settings::Verdict::Ask => None,
    }
}

pub(super) fn remember_notifications(origin: &str, allow: bool) {
    site_settings::remember(origin, &asking_to_notify(), allow);
}

fn asking_to_notify() -> MediaPermissions {
    MediaPermissions {
        notifications: true,
        ..Default::default()
    }
}

// Zooms owed to sites whose call popped out: put back when the call
// returns, or on the site's next visit if the app quit first.

thread_local! {
    static OWED_ZOOMS: RefCell<Option<Map<String, Value>>> = const { RefCell::new(None) };
}

fn page_host(url: &str) -> Option<String> {
    host_range(url).map(|range| url[range].to_string())
}

/// The host a page's owed zoom is kept under in the profile, if it is kept.
/// A private window's never is: the file would say which call it was on, and
/// its zoom goes with its store anyway. Nor does it settle what a normal
/// window owes a host, which is the normal profile's zoom, not its own.
fn owed_host(url: &str, private: bool) -> Option<String> {
    page_host(url).filter(|_| !private)
}

fn owed_zooms_path() -> Option<PathBuf> {
    Some(crate::prefs::profile_dir()?.join("call-zooms.json"))
}

/// Runs `f` on the owed zooms, saving them if it says they changed.
fn with_owed_zooms<R>(f: impl FnOnce(&mut Map<String, Value>) -> (R, bool)) -> R {
    OWED_ZOOMS.with(|owed| {
        let mut owed = owed.borrow_mut();
        let owed = owed.get_or_insert_with(|| {
            owed_zooms_path()
                .map_or_else(Map::new, |path| crate::prefs::load_object(&path).into_map())
        });
        let (result, changed) = f(owed);
        if changed {
            if let Some(path) = owed_zooms_path() {
                crate::prefs::save_object(&path, owed.clone(), "call zooms");
            }
        }
        result
    })
}

fn owe_zoom(host: &str, zoom: f64) {
    with_owed_zooms(|owed| {
        let changed = !owed.contains_key(host);
        if changed {
            owed.insert(host.to_string(), Value::from(zoom));
        }
        ((), changed)
    })
}

/// The zoom `host` had before its call popped out, if it is still owed;
/// it is not owed after this.
fn settle_zoom(host: &str) -> Option<f64> {
    with_owed_zooms(|owed| {
        let zoom = owed.remove(host).and_then(|zoom| zoom.as_f64());
        (zoom, zoom.is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_window_owes_no_zoom_to_the_profile() {
        let url = "https://meet.google.com/abc-defg-hij";
        assert_eq!(owed_host(url, false).as_deref(), Some("meet.google.com"));
        assert_eq!(owed_host(url, true), None);
    }

    #[test]
    fn allow_waits_for_the_strip_to_have_been_seen() {
        let now = Instant::now();
        assert!(!allow_is_ready(None, now));
        assert!(!allow_is_ready(Some(now), now));
        assert!(allow_is_ready(Some(now), now + ALLOW_DELAY));
    }

    fn devices(camera: bool, microphone: bool, screen: bool) -> MediaPermissions {
        MediaPermissions {
            camera,
            microphone,
            screen,
            ..Default::default()
        }
    }

    #[test]
    fn the_prompt_names_what_is_asked() {
        assert_eq!(
            describe(&devices(true, true, false)),
            "use your camera and microphone"
        );
        assert_eq!(
            describe(&devices(false, true, false)),
            "use your microphone"
        );
        assert_eq!(
            describe(&devices(false, false, true)),
            "share your entire screen"
        );
    }

    #[test]
    fn each_kind_of_request_has_its_own_words() {
        let location = MediaPermissions {
            location: true,
            ..Default::default()
        };
        assert_eq!(describe(&location), "know your location");
        let notifications = MediaPermissions {
            notifications: true,
            ..Default::default()
        };
        assert_eq!(describe(&notifications), "show notifications");
        let clipboard = MediaPermissions {
            clipboard: true,
            ..Default::default()
        };
        assert_eq!(describe(&clipboard), "read your clipboard");
        let other = MediaPermissions {
            other: Some("use MIDI devices"),
            ..Default::default()
        };
        assert_eq!(describe(&other), "use MIDI devices");
    }

    #[test]
    fn several_requests_in_one_read_as_a_list() {
        let wants = MediaPermissions {
            microphone: true,
            location: true,
            notifications: true,
            ..Default::default()
        };
        assert_eq!(
            describe(&wants),
            "use your microphone, know your location and show notifications"
        );
    }

    #[test]
    fn the_icon_follows_what_is_asked() {
        assert_eq!(request_icon(&devices(false, false, true)), "screen-share");
        let location = MediaPermissions {
            location: true,
            ..Default::default()
        };
        assert_eq!(request_icon(&location), "map-pin");
    }

    #[test]
    fn the_controls_script_presses_only_when_asked() {
        assert!(controls_script(None).contains(r#"const press = "";"#));
        assert!(controls_script(Some(Control::Camera)).contains(r#"const press = "cam";"#));
        assert!(controls_script(None).contains("gpui-cef:message:"));
    }
}
