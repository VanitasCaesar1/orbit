//! Extension pages that are not tabs: windows of their own, sign-in windows,
//! and side panels. Wallets lean on the first: a signing request is a small
//! window, and closing it means no.

use gpui::{
    div, point, prelude::*, px, rgba, size, AnyElement, App, Bounds, Context, Entity, Focusable,
    MouseButton, Pixels, Render, SharedString, Subscription, TitlebarOptions, WeakEntity, Window,
    WindowBounds, WindowHandle, WindowOptions,
};
use gpui_cef::{Webview, WebviewEvent, WebviewOptions};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

use super::{Hub, Outcome, Snapshot, Waiting};
use crate::{
    browser::{BrowserWindow, PAGE_MARGIN, PAGE_RADIUS},
    extensions::{access, identity},
    style::*,
};

/// What an extension is told when it asks for something a first run has no
/// room for: a window, popup or panel over the welcome page.
pub(super) const NOT_YET: &str = "The browser isn't open yet";

/// Whether `windows.create` asks for a window of its own: see `create_window`.
pub(super) fn is_popup(data: &Value) -> bool {
    matches!(data["type"].as_str(), Some("popup" | "panel"))
}

const PANEL_WIDTH: f32 = 360.;
const PANEL_HEADER_HEIGHT: f32 = 30.;
const WINDOW_DEFAULT_WIDTH: f32 = 480.;
const WINDOW_DEFAULT_HEIGHT: f32 = 640.;
const WINDOW_MIN: f32 = 200.;
const WINDOW_MAX: f32 = 4000.;

/// A sign-in in progress, answering a call once it reaches the redirect.
pub(in crate::browser) struct AuthFlow {
    call: String,
    /// `identity.getAuthToken`, which keeps the token under these.
    scopes: Option<Vec<String>>,
}

pub(in crate::browser) struct PageWindow {
    pub(super) id: i64,
    extension: String,
    pub(super) handle: WindowHandle<ExtensionWindow>,
    page: Entity<Webview>,
    /// A sign-in window, which extensions never see among their windows.
    auth: Option<AuthFlow>,
}

pub(in crate::browser) struct SidePanel {
    extension: String,
    page: Entity<Webview>,
    _events: Subscription,
}

/// Where a new window goes. What an extension asks for holds as long as it is
/// on some screen: it does not get to place a window where nobody can see it.
fn window_placement(
    data: &Value,
    around: Option<Bounds<Pixels>>,
    screens: &[Bounds<Pixels>],
) -> Bounds<Pixels> {
    let number = |key: &str| data[key].as_f64().map(|number| number as f32);
    let length =
        |key: &str, default: f32| number(key).unwrap_or(default).clamp(WINDOW_MIN, WINDOW_MAX);
    let wanted = size(
        px(length("width", WINDOW_DEFAULT_WIDTH)),
        px(length("height", WINDOW_DEFAULT_HEIGHT)),
    );
    let requested = number("left")
        .zip(number("top"))
        .map(|(left, top)| point(px(left), px(top)))
        .filter(|origin| screens.iter().any(|screen| screen.contains(origin)));
    let centered = || {
        around.map_or(point(px(120.), px(120.)), |around| {
            point(
                around.origin.x + (around.size.width - wanted.width) / 2.,
                around.origin.y + (around.size.height - wanted.height) / 2.,
            )
        })
    };
    Bounds {
        origin: requested.unwrap_or_else(centered),
        size: wanted,
    }
}

/// A window's title. There is no address bar, and an extension can point one
/// of these at any site, so for the web the title starts with where it is.
fn window_title(url: &str, title: &str) -> String {
    let site = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|rest| rest.split(['/', '?', '#']).next());
    match site {
        Some(site) if title.is_empty() => site.to_string(),
        Some(site) => format!("{site}: {title}"),
        None => title.to_string(),
    }
}

impl Hub {
    pub(super) fn focused_page_window(&self, cx: &App) -> Option<i64> {
        let active = cx.active_window()?.window_id();
        let listed = |window: &&PageWindow| window.auth.is_none();
        self.page_windows
            .iter()
            .filter(listed)
            .find(|window| window.handle.window_id() == active)
            .map(|window| window.id)
    }

    /// A window's one page, as a tab. `None` until it has its id.
    fn page_tab(&self, window: &PageWindow, cx: &App) -> Option<Value> {
        let page = window.page.read(cx);
        Some(json!({
            "id": self.tab_ids.get(&page.target_id()?)?,
            "index": 0,
            "windowId": window.id,
            "url": page.url(),
            "title": page.title(),
            "active": true,
            "highlighted": true,
            "selected": true,
            "pinned": false,
            "audible": false,
            "mutedInfo": { "muted": page.is_audio_muted() },
            "status": if page.is_loading() { "loading" } else { "complete" },
            "incognito": false,
            "discarded": false,
            "autoDiscardable": true,
            "groupId": -1,
        }))
    }

    pub(super) fn add_page_windows(&self, snapshot: &mut Snapshot, cx: &App) {
        for window in self
            .page_windows
            .iter()
            .filter(|window| window.auth.is_none())
        {
            let focused = window.id == snapshot.focused;
            snapshot
                .windows
                .push(self.window_info(window.id, "popup", focused));
            snapshot.tabs.extend(self.page_tab(window, cx));
        }
    }

    pub(super) fn page_window_with_tab(&self, tab: i64, cx: &App) -> Option<i64> {
        self.page_windows
            .iter()
            .filter(|window| window.auth.is_none())
            .find(|window| {
                self.page_tab(window, cx)
                    .is_some_and(|known| known["id"] == tab)
            })
            .map(|window| window.id)
    }

    /// A sign-in window is the browser's: no extension's calls can touch one,
    /// or another could steer it to the redirect and take the token.
    pub(super) fn is_sign_in_window(&self, id: i64) -> bool {
        let found = self.page_windows.iter().find(|window| window.id == id);
        found.is_some_and(|window| window.auth.is_some())
    }

    pub(super) fn has_page_window_without_tab_id(&self, cx: &App) -> bool {
        self.page_windows.iter().any(|window| {
            window
                .page
                .read(cx)
                .target_id()
                .is_some_and(|target| !self.tab_ids.contains_key(&target))
        })
    }

    /// A window with its tab, once that has an id.
    pub(super) fn page_window_info(&self, id: i64, extension: &str, cx: &App) -> Option<Value> {
        let window = self.page_windows.iter().find(|window| window.id == id)?;
        let tab = self.tab_seen_by(extension, self.page_tab(window, cx)?);
        let focused = self.focused_page_window(cx) == Some(id);
        let mut info = self.window_info(id, "popup", focused);
        info["tabs"] = json!([tab]);
        Some(info)
    }

    pub(super) fn update_page_window_tab(
        &mut self,
        id: i64,
        url: Option<String>,
        extension: &str,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let window = self
            .page_windows
            .iter()
            .find(|window| window.id == id)
            .ok_or("No window")?;
        if let Some(url) = url {
            window.page.read(cx).load_url(&url);
        }
        let tab = self.page_tab(window, cx).unwrap_or(Value::Null);
        Ok(self.tab_seen_by(extension, tab))
    }

    /// `windows.create`. A popup is a window of its own, which is what wallets
    /// and password managers expect back; anything else is a tab, Orbit having
    /// no notion of a second tab strip for one extension.
    pub(super) fn create_window(
        &mut self,
        extension: &str,
        data: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Outcome, String> {
        let url = match &data["url"] {
            Value::Array(urls) => urls.first().cloned().unwrap_or(Value::Null),
            url => url.clone(),
        };
        if !is_popup(data) {
            return self.create_window_as_tab(extension, &url, cx);
        }
        let url = match url.as_str() {
            Some(url) => access::resolve_url(extension, url)?,
            None => "about:blank".to_string(),
        };
        self.refresh_bounds(cx);
        let around = self
            .focused_window(cx)
            .and_then(|(id, _)| self.window_bounds.get(&id).copied());
        let screens: Vec<_> = cx
            .displays()
            .iter()
            .map(|display| display.bounds())
            .collect();
        let bounds = window_placement(data, around, &screens);
        let focus = data["focused"].as_bool() != Some(false);
        let id = self.open_page_window(extension, url, bounds, focus, None, cx)?;
        Ok(Outcome::Opened(Waiting::PageWindow(id)))
    }

    fn open_page_window(
        &mut self,
        extension: &str,
        url: String,
        bounds: Bounds<Pixels>,
        focus: bool,
        auth: Option<AuthFlow>,
        cx: &mut Context<Self>,
    ) -> Result<i64, String> {
        // No window goes over a first run, so no sign-in either: turned
        // down, for the extension to ask again once the browser is open.
        if crate::browser::onboarding_under_way() {
            return Err(NOT_YET.into());
        }
        let id = super::next_window_id();
        let hub = cx.weak_entity();
        let owner = extension.to_string();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from(window_title(&url, ""))),
                ..Default::default()
            }),
            // As for popups: nothing may take the keyboard during test runs.
            focus: focus && crate::dev::var("ORBIT_DEV_BACKGROUND").is_err(),
            ..Default::default()
        };
        let page_options = self.page_options(url.clone());
        let mut made = None;
        let handle = cx
            .open_window(options, |window, cx| {
                let page = cx.new(|cx| {
                    Webview::new(
                        window,
                        cx,
                        WebviewOptions {
                            windowed: true,
                            reserved_shortcuts: vec!["cmd-w".to_string()],
                            ..page_options
                        },
                    )
                });
                window.focus(&page.focus_handle(cx), cx);
                made = Some(page.clone());
                cx.new(|cx| ExtensionWindow::new(id, owner, page, hub, window, cx))
            })
            .map_err(|error| error.to_string())?;
        let page = made.ok_or("The window has no page")?;
        self.page_windows.push(PageWindow {
            id,
            extension: extension.to_string(),
            handle,
            page,
            auth,
        });
        Ok(id)
    }

    /// `windows.update`. gpui can resize a window but not move one, so `left`
    /// and `top` go unheard.
    pub(super) fn update_window(&mut self, id: i64, info: &Value, cx: &mut Context<Self>) {
        let focus = info["focused"] == true;
        let resize = info["width"]
            .as_f64()
            .zip(info["height"].as_f64())
            .map(|(width, height)| {
                let side = |length: f64| px((length as f32).clamp(WINDOW_MIN, WINDOW_MAX));
                size(side(width), side(height))
            });
        if self.is_sign_in_window(id) {
            return;
        }
        if let Some(window) = self.page_windows.iter().find(|window| window.id == id) {
            window
                .handle
                .update(cx, |_, window, _| {
                    if focus && !crate::browser::onboarding_under_way() {
                        window.activate_window();
                    }
                    if let Some(resize) = resize {
                        window.resize(resize);
                    }
                })
                .ok();
        } else if let Some((_, handle)) = self.windows.iter().find(|(window, _)| *window == id) {
            // During a first run no other window comes in front of it.
            let first_run = handle.read(cx).is_ok_and(|this| this.is_onboarding());
            if focus && (first_run || !crate::browser::onboarding_under_way()) {
                handle
                    .update(cx, |_, window, _| window.activate_window())
                    .ok();
            }
        }
    }

    /// Whether `id` was such a window. Its entry goes when the window does.
    pub(super) fn close_page_window(&mut self, id: i64, cx: &mut Context<Self>) -> bool {
        let Some(window) = self.page_windows.iter().find(|window| window.id == id) else {
            return false;
        };
        let handle = window.handle;
        // Not from inside a callback of that very window.
        cx.defer(move |cx| {
            handle
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        });
        true
    }

    pub(super) fn close_windows_of(&mut self, extension: &str, cx: &mut Context<Self>) {
        let ids: Vec<_> = self
            .page_windows
            .iter()
            .filter(|window| window.extension == extension)
            .map(|window| window.id)
            .collect();
        for id in ids {
            self.close_page_window(id, cx);
        }
        self.close_panels_of(extension, cx);
    }

    /// The page in a window of ours moved, or changed title.
    fn on_page_window_changed(&mut self, id: i64, url: &str, cx: &mut Context<Self>) {
        let reached = self.page_windows.iter().position(|window| {
            window.id == id
                && window.auth.is_some()
                && identity::is_redirect(&window.extension, url)
        });
        if let Some(index) = reached {
            let mut window = self.page_windows.remove(index);
            if let Some(flow) = window.auth.take() {
                self.finish_sign_in(&window.extension, flow, Some(url), cx);
            }
            let handle = window.handle;
            cx.defer(move |cx| {
                handle
                    .update(cx, |_, window, _| window.remove_window())
                    .ok();
            });
        }
        self.schedule_sync(cx);
    }

    fn on_page_window_closed(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(index) = self.page_windows.iter().position(|window| window.id == id) {
            let window = self.page_windows.remove(index);
            if let Some(flow) = window.auth {
                self.finish_sign_in(&window.extension, flow, None, cx);
            }
        }
        self.window_bounds.remove(&id);
        self.schedule_sync(cx);
    }

    fn finish_sign_in(
        &mut self,
        extension: &str,
        flow: AuthFlow,
        redirect: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        const REFUSED: &str = "The user did not approve access.";
        let result = match (redirect, flow.scopes) {
            (None, _) => Err(REFUSED.to_string()),
            (Some(redirect), None) => Ok(Value::from(redirect)),
            (Some(redirect), Some(scopes)) => match identity::token_in(redirect) {
                Some((token, lifetime)) => {
                    let expires = Instant::now() + Duration::from_secs(lifetime);
                    self.tokens.insert(
                        (extension.to_string(), scopes.clone()),
                        (token.clone(), expires),
                    );
                    Ok(json!({ "token": token, "grantedScopes": scopes }))
                }
                None => Err(REFUSED.to_string()),
            },
        };
        self.reply(extension, &flow.call, result, cx);
    }

    fn open_sign_in(
        &mut self,
        extension: &str,
        call: &str,
        url: String,
        scopes: Option<Vec<String>>,
        cx: &mut Context<Self>,
    ) -> Result<Outcome, String> {
        self.refresh_bounds(cx);
        let around = self
            .focused_window(cx)
            .and_then(|(id, _)| self.window_bounds.get(&id).copied());
        let flow = AuthFlow {
            call: call.to_string(),
            scopes,
        };
        let bounds = window_placement(&Value::Null, around, &[]);
        self.open_page_window(extension, url, bounds, true, Some(flow), cx)?;
        Ok(Outcome::Pending)
    }

    /// `identity.launchWebAuthFlow`. Without `interactive` Chrome tries it out
    /// of sight and fails if it needs the user, which is nearly always, so
    /// that is where Orbit stops.
    pub(super) fn start_web_auth(
        &mut self,
        extension: &str,
        call: &str,
        details: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Outcome, String> {
        let url = details["url"].as_str().ok_or("No URL to sign in at")?;
        let url = access::resolve_url(extension, url)?;
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err(format!("Cannot sign in at {url}"));
        }
        if details["interactive"] != true {
            return Err("User interaction required.".into());
        }
        self.open_sign_in(extension, call, url, None, cx)
    }

    /// `identity.getAuthToken`, by way of a Google sign-in.
    pub(super) fn start_auth_token(
        &mut self,
        extension: &str,
        call: &str,
        details: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Outcome, String> {
        let (client, declared) = self
            .extension(extension)
            .and_then(|extension| extension.info.oauth2.clone())
            .ok_or("OAuth2 client id missing from the manifest")?;
        let asked: Option<Vec<String>> = details["scopes"].as_array().map(|scopes| {
            scopes
                .iter()
                .filter_map(|scope| scope.as_str().map(str::to_string))
                .collect()
        });
        let scopes = asked.unwrap_or(declared);
        if scopes.is_empty() {
            return Err("Invalid OAuth2 scopes.".into());
        }
        let key = (extension.to_string(), scopes.clone());
        if let Some((token, expires)) = self.tokens.get(&key) {
            if *expires > Instant::now() {
                let answer = json!({ "token": token, "grantedScopes": scopes });
                return Ok(Outcome::Done(answer));
            }
        }
        if details["interactive"] != true {
            return Err("OAuth2 not granted or revoked.".into());
        }
        let url = identity::google_sign_in(extension, &client, &scopes);
        self.open_sign_in(extension, call, url, Some(scopes), cx)
    }

    /// What a page outside a tab wants opened: a link with a target, or
    /// `window.open`. Goes by the same rules as `tabs.create`.
    pub(super) fn on_extension_page_event(
        &mut self,
        extension: &str,
        event: &WebviewEvent,
        cx: &mut Context<Self>,
    ) {
        let url = match event {
            WebviewEvent::OpenUrl { url, .. } => url,
            WebviewEvent::PopupOpened { popup, url, .. } => {
                Webview::decline(*popup);
                url
            }
            _ => return,
        };
        if let Err(error) = self.create_tab(extension, &json!({ "url": url }), cx) {
            log::warn!("{extension} tried to open a page: {error}");
        }
    }

    /// `window.close()`, from a page that may be anywhere. `href` tells a side
    /// panel, which has no tab, from the rest.
    pub(super) fn close_page(
        &mut self,
        extension: &str,
        tab: Option<i64>,
        href: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let tab = tab.filter(|id| {
            self.page_window_with_tab(*id, cx).is_some() || self.find_tab(*id, cx).is_some()
        });
        if let Some(tab) = tab {
            self.close_tab(tab, cx);
            return;
        }
        let panel = self.panels.iter().find(|(_, panel)| {
            panel.extension == extension && Some(panel.page.read(cx).url().as_str()) == href
        });
        if let Some(window) = panel.map(|(window, _)| *window) {
            self.close_panel(window, cx);
            return;
        }
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.extension == extension)
        {
            self.close_popup(cx);
        }
    }

    /// The panel page in force for an extension and tab, if any is.
    pub(super) fn panel_path(&self, extension: &str, tab: Option<i64>) -> Option<String> {
        let key = |tab| (extension.to_string(), tab);
        if self.panels_off.contains(&key(tab)) || self.panels_off.contains(&key(None)) {
            return None;
        }
        self.panel_paths
            .get(&key(tab))
            .or_else(|| self.panel_paths.get(&key(None)))
            .cloned()
            .or_else(|| self.extension(extension)?.info.side_panel.clone())
    }

    pub(super) fn set_panel_options(
        &mut self,
        extension: &str,
        options: &Value,
    ) -> Result<(), String> {
        let key = (extension.to_string(), options["tabId"].as_i64());
        if let Some(path) = options["path"].as_str() {
            let page = access::own_page(extension, path)
                .ok_or_else(|| format!("Cannot use {path} as a side panel"))?;
            self.panel_paths.insert(key.clone(), page);
        }
        match options["enabled"].as_bool() {
            Some(false) => {
                self.panels_off.insert(key);
            }
            Some(true) => {
                self.panels_off.remove(&key);
            }
            None => {}
        }
        Ok(())
    }

    /// `sidePanel.open`: beside the page in the window asked for, or the
    /// focused one. A panel asked for from a window with none goes there too.
    pub(super) fn open_panel(
        &mut self,
        extension: &str,
        details: &Value,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let tab = details["tabId"].as_i64();
        let path = self
            .panel_path(extension, tab)
            .ok_or("This extension has no side panel")?;
        let page = access::own_page(extension, &path)
            .ok_or_else(|| format!("Cannot use {path} as a side panel"))?;
        let of_tab = tab.and_then(|tab| {
            self.snapshot(cx)
                .tabs
                .iter()
                .find(|known| known["id"] == tab)
                .and_then(|known| known["windowId"].as_i64())
        });
        let wanted = details["windowId"].as_i64().or(of_tab);
        let (window_id, handle) = self
            .windows
            .iter()
            .find(|(id, _)| Some(*id) == wanted)
            .copied()
            .or_else(|| self.focused_window(cx))
            .ok_or("No window")?;
        // Whichever window it names: none beside a first run's welcome page.
        if handle.read(cx).is_ok_and(|this| this.is_onboarding()) {
            return Err(NOT_YET.into());
        }
        let url = format!("chrome-extension://{extension}/{page}");
        if let Some(panel) = self.panels.get(&window_id) {
            if panel.extension == extension && panel.page.read(cx).url() == url {
                return Ok(());
            }
        }
        self.close_panel(window_id, cx);
        let page_options = self.page_options(url.clone());
        let view = handle
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    Webview::new(
                        window,
                        cx,
                        WebviewOptions {
                            windowed: crate::dev::var("ORBIT_OSR").is_err(),
                            reserved_shortcuts: crate::actions::browser_shortcuts(),
                            corner_radius: PAGE_RADIUS,
                            ..page_options
                        },
                    )
                })
            })
            .map_err(|error| error.to_string())?;
        let owner = extension.to_string();
        let events = cx.subscribe(&view, move |this, _, event: &WebviewEvent, cx| {
            this.on_extension_page_event(&owner, event, cx)
        });
        self.panels.insert(
            window_id,
            SidePanel {
                extension: extension.to_string(),
                page: view,
                _events: events,
            },
        );
        self.send_event(
            extension,
            "sidePanel.onOpened",
            json!([{ "path": page, "windowId": window_id }]),
            cx,
        );
        cx.notify();
        Ok(())
    }

    fn close_panel(&mut self, window: i64, cx: &mut Context<Self>) {
        if let Some(panel) = self.panels.remove(&window) {
            self.send_event(
                &panel.extension,
                "sidePanel.onClosed",
                json!([{ "windowId": window }]),
                cx,
            );
            cx.notify();
        }
    }

    pub(super) fn close_panels_of(&mut self, extension: &str, cx: &mut Context<Self>) {
        let windows: Vec<_> = self
            .panels
            .iter()
            .filter(|(_, panel)| panel.extension == extension)
            .map(|(window, _)| *window)
            .collect();
        for window in windows {
            self.close_panel(window, cx);
        }
    }

    /// The toolbar's way in: a press opens the panel, and closes it again.
    pub(super) fn toggle_panel(&mut self, extension: &str, cx: &mut Context<Self>) {
        let focused = self.focused_window(cx).map(|(id, _)| id);
        let open = focused.filter(|id| {
            self.panels
                .get(id)
                .is_some_and(|panel| panel.extension == extension)
        });
        if let Some(window) = open {
            self.close_panel(window, cx);
        } else if let Err(error) = self.open_panel(extension, &Value::Null, cx) {
            log::warn!("could not open a side panel: {error}");
        }
    }

    /// `runtime.getContexts` for what Chromium takes for ordinary tabs here:
    /// extensions use it to tell whether their popup or panel is open.
    pub(super) fn page_contexts(&self, extension: &str, cx: &App) -> Vec<Value> {
        let context = |kind: &str, page: &Entity<Webview>| {
            let url = page.read(cx).url();
            json!({
                "contextId": "",
                "contextType": kind,
                "documentOrigin": access::origin(&url),
                "documentUrl": url,
                "frameId": 0,
                "incognito": false,
                "tabId": -1,
                "windowId": -1,
            })
        };
        let popup = self
            .popup
            .as_ref()
            .filter(|popup| popup.extension == extension)
            .map(|popup| context("POPUP", &popup.page));
        let panels = self
            .panels
            .values()
            .filter(|panel| panel.extension == extension)
            .map(|panel| context("SIDE_PANEL", &panel.page));
        popup.into_iter().chain(panels).collect()
    }
}

/// A page in a plain window of its own. It has the usual title bar, which is
/// what it has instead of an address bar.
pub(in crate::browser) struct ExtensionWindow {
    page: Entity<Webview>,
    _subscriptions: Vec<Subscription>,
}

impl ExtensionWindow {
    fn new(
        id: i64,
        extension: String,
        page: Entity<Webview>,
        hub: WeakEntity<Hub>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (moved, opened, closed) = (hub.clone(), hub.clone(), hub);
        let subscriptions = vec![
            cx.observe_in(&page, window, move |_, page, window, cx| {
                let (url, title) = {
                    let page = page.read(cx);
                    (page.url(), page.title())
                };
                window.set_window_title(&window_title(&url, &title));
                moved
                    .update(cx, |hub, cx| hub.on_page_window_changed(id, &url, cx))
                    .ok();
            }),
            cx.subscribe_in(
                &page,
                window,
                move |_, _, event: &WebviewEvent, window, cx| {
                    if matches!(event, WebviewEvent::CloseRequested) {
                        window.remove_window();
                        return;
                    }
                    opened
                        .update(cx, |hub, cx| {
                            hub.on_extension_page_event(&extension, event, cx)
                        })
                        .ok();
                },
            ),
            cx.on_release(move |_, cx| {
                // After this release: closing can come from inside the hub.
                cx.defer(move |cx| {
                    closed
                        .update(cx, |hub, cx| hub.on_page_window_closed(id, cx))
                        .ok();
                });
            }),
        ];
        Self {
            page,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for ExtensionWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_action(cx.listener(|_, _: &crate::actions::CloseTab, window, _| {
                window.remove_window();
            }))
            .child(self.page.clone())
    }
}

impl BrowserWindow {
    /// The extension panel of this window, right of the page.
    pub(in crate::browser) fn render_extension_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // A first run is its welcome page alone.
        if self.is_onboarding() {
            return None;
        }
        let hub_entity = self.space_hub(cx)?;
        let hub = hub_entity.read(cx);
        let handle = window.window_handle().downcast::<BrowserWindow>()?;
        let (window_id, _) = hub.windows.iter().find(|(_, known)| *known == handle)?;
        let window_id = *window_id;
        let panel = hub.panels.get(&window_id)?;
        let name = hub
            .extension(&panel.extension)
            .map(|extension| extension.info.name.clone())
            .unwrap_or_default();
        let close = {
            let hub = hub_entity.clone();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                hub.update(cx, |hub, cx| hub.close_panel(window_id, cx));
            }
        };
        Some(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .w(px(PANEL_WIDTH))
                .h_full()
                .py(px(PAGE_MARGIN))
                .pr(px(PAGE_MARGIN))
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_between()
                        .h(px(PANEL_HEADER_HEIGHT))
                        .px_2()
                        .text_sm()
                        .text_color(rgba(colors().text_dim))
                        .child(div().min_w_0().truncate().child(SharedString::from(name)))
                        .child(
                            div()
                                .id("extension-panel-close")
                                .flex_shrink_0()
                                .rounded(px(5.))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgba(colors().glass_hover)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(close)
                                .child(icon("x", rgba(colors().text_dim))),
                        ),
                )
                .child(div().flex_1().min_h_0().child(panel.page.clone()))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Bounds<Pixels> {
        Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1600.), px(1000.)),
        }
    }

    #[test]
    fn a_window_goes_where_it_asked_while_that_is_on_a_screen() {
        let data = json!({ "left": 100, "top": 50, "width": 360, "height": 620 });
        let placed = window_placement(&data, None, &[screen()]);
        assert_eq!(placed.origin, point(px(100.), px(50.)));
        assert_eq!(placed.size, size(px(360.), px(620.)));
    }

    #[test]
    fn a_window_cannot_hide_off_every_screen() {
        let around = Bounds {
            origin: point(px(200.), px(100.)),
            size: size(px(1000.), px(800.)),
        };
        let data = json!({ "left": 99999, "top": -99999, "width": 400, "height": 400 });
        let placed = window_placement(&data, Some(around), &[screen()]);
        assert_eq!(placed.origin, point(px(500.), px(300.)));
    }

    #[test]
    fn a_window_stays_a_usable_size() {
        let tiny = window_placement(&json!({ "width": 1, "height": -5 }), None, &[]);
        assert_eq!(tiny.size, size(px(WINDOW_MIN), px(WINDOW_MIN)));
        let huge = window_placement(&json!({ "width": 1e9, "height": 1e9 }), None, &[]);
        assert_eq!(huge.size, size(px(WINDOW_MAX), px(WINDOW_MAX)));
        let any = window_placement(&Value::Null, None, &[]);
        assert_eq!(
            any.size,
            size(px(WINDOW_DEFAULT_WIDTH), px(WINDOW_DEFAULT_HEIGHT))
        );
    }

    #[test]
    fn a_window_on_the_web_says_which_site_it_shows() {
        assert_eq!(
            window_title("https://evil.example/login", "Sign in to Google"),
            "evil.example: Sign in to Google"
        );
        assert_eq!(window_title("https://a.com/x", ""), "a.com");
        assert_eq!(
            window_title("chrome-extension://abc/notification.html", "MetaMask"),
            "MetaMask"
        );
    }
}
