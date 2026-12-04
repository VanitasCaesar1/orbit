//! Pages that want to go somewhere else: new tabs, popups, new windows, and
//! addresses handed to Orbit from outside.

use std::{cell::RefCell, collections::HashMap, path::Path, rc::Rc};

use gpui::{
    prelude::*, App, AsyncApp, Bounds, Context, DisplayId, Entity, Pixels, Window, WindowHandle,
};
use gpui_cef::{Disposition, EphemeralStore, PopupId, Webview};

use super::{
    external, fullscreen::PageFullscreen, home_url, profiles::for_page, shared::SharedSpaces,
    split::Splits, BrowserWindow, Space, Tab,
};
use crate::{
    style::{SpaceTheme, ThemeColor},
    url::{is_address, normalize_url},
};

/// One window's state to do with all of that.
#[derive(Default)]
pub(super) struct Links {
    /// Which tab opened which, so the links of one page land in order under
    /// it.
    opened_by: HashMap<u64, u64>,
    /// The page that has taken the whole window.
    pub(super) fullscreen: Option<PageFullscreen>,
    /// Pages waiting to hear whether they may open another app, by tab.
    pub(super) asks: HashMap<u64, external::Ask>,
    /// Set on a private window: where its pages keep what they know.
    pub(super) private: Option<EphemeralStore>,
    /// Set on an agent's window: what it knows of its agent.
    pub(super) agent: Option<super::agent::AgentMark>,
    pub(super) splits: Splits,
    /// Where links can be dropped, once the window has been drawn.
    pub(super) link_drop: Option<crate::link_drop::LinkDropArea>,
}

/// What a new browser window opens with.
pub struct WindowStart {
    opening: Opening,
    private: Option<EphemeralStore>,
    /// An agent's window, and what the agent calls itself.
    agent: Option<String>,
    bounds: Option<Bounds<Pixels>>,
    /// The display `bounds` are on.
    display: Option<DisplayId>,
    source: Option<Source>,
}

/// What a window's first page comes from, if a page or tab of another window.
struct Source {
    space: u64,
    profile: Option<String>,
}

enum Opening {
    Home,
    /// What a window had open last time.
    Saved(Box<crate::session::SavedWindow>),
    Urls(Vec<String>),
    /// Addresses from other apps, each for the space its site is routed to.
    Arrived(Vec<String>),
    Popup(PopupId),
    Tab(Box<(Tab, Carried)>),
}

/// What goes with a tab to another window, besides itself.
#[derive(Default)]
pub(super) struct Carried {
    from: Option<(WindowHandle<BrowserWindow>, u64)>,
    share: Option<super::share::Share>,
    strip: Option<u64>,
}

impl WindowStart {
    pub fn home() -> Self {
        Self::opening(Opening::Home, None)
    }

    /// What a window had open last time.
    pub fn restored(saved: crate::session::SavedWindow) -> Self {
        Self::opening(Opening::Saved(Box::new(saved)), None)
    }

    /// `urls` as tabs, or the home page if there are none.
    pub fn urls(urls: Vec<String>) -> Self {
        match urls.is_empty() {
            true => Self::home(),
            false => Self::opening(Opening::Urls(urls), None),
        }
    }

    /// Addresses other apps handed over, or the home page if there are none.
    pub fn arrived(urls: Vec<String>) -> Self {
        match urls.is_empty() {
            true => Self::home(),
            false => Self::opening(Opening::Arrived(urls), None),
        }
    }

    /// A private window. `None` if the browser cannot make one, which should
    /// not look like it worked.
    pub fn private() -> Option<Self> {
        Some(Self::opening(Opening::Home, Some(EphemeralStore::new()?)))
    }

    /// The home page, in a private window if `private` is set.
    pub(super) fn private_with(private: Option<EphemeralStore>) -> Self {
        Self::opening(Opening::Home, private)
    }

    fn opening(opening: Opening, private: Option<EphemeralStore>) -> Self {
        Self {
            opening,
            private,
            agent: None,
            bounds: None,
            display: None,
            source: None,
        }
    }

    /// A window for an agent to work in, with nothing open in it yet. See
    /// `browser/agent.rs`.
    pub fn agent(name: String) -> Self {
        Self {
            agent: Some(name),
            ..Self::opening(Opening::Urls(Vec::new()), None)
        }
    }

    pub fn is_private(&self) -> bool {
        self.private.is_some()
    }

    pub fn is_agent(&self) -> bool {
        self.agent.is_some()
    }

    /// Where it goes, if not in the middle of the screen.
    pub fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.bounds
    }

    pub fn display(&self) -> Option<DisplayId> {
        self.display
    }

    /// What it had open last time, if that is what it opens with.
    pub fn saved(&self) -> Option<&crate::session::SavedWindow> {
        match &self.opening {
            Opening::Saved(saved) => Some(saved),
            _ => None,
        }
    }
}

/// Addresses macOS hands over. They can arrive before gpui has started, so
/// the first ones wait for a window to open with.
#[derive(Clone, Default)]
pub struct Arrivals(Rc<RefCell<ArrivalsState>>);

#[derive(Default)]
struct ArrivalsState {
    waiting: Vec<String>,
    /// Set once the app runs.
    cx: Option<AsyncApp>,
}

impl Arrivals {
    /// From macOS, with gpui's App maybe in use: never opens anything here.
    pub fn arrive(&self, urls: Vec<String>) {
        let mut state = self.0.borrow_mut();
        match &state.cx {
            Some(cx) => cx
                .spawn(async move |cx| cx.update(|cx| open_urls(urls, cx)))
                .detach(),
            None => state.waiting.extend(urls),
        }
    }

    /// What has come in so far. From here on addresses open as they arrive.
    pub fn take_waiting(&self, cx: &App) -> Vec<String> {
        let mut state = self.0.borrow_mut();
        state.cx = Some(cx.to_async());
        let waiting = std::mem::take(&mut state.waiting);
        waiting.iter().filter_map(|url| incoming_url(url)).collect()
    }
}

/// The frontmost browser window that links from elsewhere can open in, which
/// a private one is not.
pub fn frontmost_window(cx: &App) -> Option<WindowHandle<BrowserWindow>> {
    cx.window_stack()
        .unwrap_or_else(|| cx.windows())
        .into_iter()
        .filter_map(|window| window.downcast::<BrowserWindow>())
        // Nor one that is still being opened: it has nowhere to put a link.
        .find(|window| {
            window.read(cx).is_ok_and(|window| {
                !window.is_opening() && !window.is_private() && !window.is_agent()
            })
        })
}

/// The space an address from outside is routed to in Settings, if that
/// space is still there.
fn routed_space(url: &str, cx: &App) -> Option<u64> {
    let routes = &crate::settings::current().link_routes;
    crate::routes::space_for(routes, url).filter(|space| SharedSpaces::has(*space, cx))
}

/// Opens addresses from outside Orbit, and brings a window forward.
pub fn open_urls(urls: Vec<String>, cx: &mut App) {
    let urls = urls.iter().filter_map(|url| incoming_url(url));
    // A site with a space of its own goes there, not to a little window.
    let little = crate::prefs::little_links();
    let (passing, urls): (Vec<String>, Vec<String>) =
        urls.partition(|url| little && routed_space(url, cx).is_none());
    let only_passing = urls.is_empty() && !passing.is_empty();
    for url in passing {
        super::little::open_link(url, cx);
    }
    if only_passing {
        cx.activate(true);
        return;
    }
    let shown = frontmost_window(cx).map(|handle| {
        handle.update(cx, |this, window, cx| {
            this.open_arrivals(urls.clone(), window, cx);
            window.activate_window();
        })
    });
    if !matches!(shown, Some(Ok(()))) {
        open_or_bring_back(urls, cx);
    }
    cx.activate(true);
}

/// Whether one of the browser's own windows is open, private ones too: not
/// an agent's, Settings or a little window.
pub fn has_window(cx: &App) -> bool {
    let mut browsers = cx
        .windows()
        .into_iter()
        .filter_map(|window| window.downcast());
    browsers.any(|window: WindowHandle<BrowserWindow>| {
        window.read(cx).is_ok_and(|window| !window.is_agent())
    })
}

/// The window that was closed last, open again as it was, if the browser has
/// been running without one since. For what would otherwise open a new
/// window for want of one to open in.
pub(super) fn bring_back(cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
    let left = super::session::take_left_behind(cx)?;
    let opened = crate::open_window(WindowStart::restored(left.saved.clone()), cx);
    if opened.is_none() {
        super::session::put_back_left_behind(left, cx);
    }
    opened
}

/// A window for when none can take what there is to open. If the last one
/// was closed and the browser left running, it comes back as it was, with
/// `urls` opened in it. Otherwise a new one, on `urls` or the home page.
pub fn open_or_bring_back(urls: Vec<String>, cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
    let Some(window) = bring_back(cx) else {
        return crate::open_window(WindowStart::arrived(urls), cx);
    };
    if !urls.is_empty() {
        window
            .update(cx, |this, window, cx| this.open_arrivals(urls, window, cx))
            .ok();
    }
    Some(window)
}

/// Opens what a second launch was given on its command line.
pub fn open_arguments(arguments: &[String], cx: &mut App) {
    open_urls(arguments.to_vec(), cx);
}

/// What an address from outside Orbit comes to, if anything: a web page or a
/// local file. Nothing else gets in this way.
pub(super) fn incoming_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with('/') {
        return Some(file_url(Path::new(raw)));
    }
    if let Some((scheme, _)) = raw.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        return matches!(scheme.as_str(), "http" | "https" | "file").then(|| raw.to_string());
    }
    // An address with an `@` in it is someone's mail, not a host.
    if raw.contains('@') || raw.starts_with("about:") || !is_address(raw) {
        return None;
    }
    normalize_url(raw, &crate::settings::current().engine())
}

/// The `file:` URL of a local path.
pub(super) fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                url.push(byte as char)
            }
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    url
}

/// What a page opening `url` in a new tab comes to.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Tab,
    OtherApp,
    /// Fine for Chromium, but not for a page to reach by asking Orbit: a page
    /// could not open these itself, and Orbit would load them on its behalf
    /// as if the user had typed them.
    Refused,
}

/// `from` is the page asking.
fn page_target(url: &str, from: &str) -> Target {
    if !gpui_cef::is_browser_url(url) {
        return Target::OtherApp;
    }
    let scheme = url.split(':').next().unwrap_or_default();
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "blob" => Target::Tab,
        "about" if url == "about:blank" => Target::Tab,
        "file" if from.starts_with("file:") => Target::Tab,
        "chrome-extension" if from.starts_with("chrome-extension:") => Target::Tab,
        _ => Target::Refused,
    }
}

/// Where a page's new window or tab lands.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    Tab,
    BackgroundTab,
    /// A small scripted popup, in a little window of its size.
    LittlePopup,
    /// A shift-clicked link, in a little window over this one (Peek).
    Peek,
    Window,
}

/// Where a page opens something, given how it asked. Only a click reaches
/// here, so a new window is always someone's shift-click. Over a fullscreen
/// window a little one would land on a desktop of its own, so there popups
/// take a tab and shift-clicks a window, as before.
fn place(disposition: Disposition, fullscreen: bool) -> Place {
    match disposition {
        Disposition::ForegroundTab => Place::Tab,
        Disposition::BackgroundTab => Place::BackgroundTab,
        Disposition::Popup if fullscreen => Place::Tab,
        Disposition::Popup => Place::LittlePopup,
        Disposition::NewWindow if fullscreen => Place::Window,
        Disposition::NewWindow => Place::Peek,
    }
}

/// Where a tab opened by `opener` goes among `tabs`, given as id and whether
/// it is pinned: right under its opener, after the tabs it opened before, so
/// they read in the order they were opened. An opener that is pinned or
/// elsewhere has nothing under it, so the tab goes to the top of Today.
fn under_opener(tabs: &[(u64, bool)], opener: u64, opened_by: &HashMap<u64, u64>) -> usize {
    let today = tabs.iter().take_while(|(_, pinned)| *pinned).count();
    let mut at = tabs
        .iter()
        .position(|(id, pinned)| *id == opener && !pinned)
        .map_or(today, |index| index + 1);
    while tabs
        .get(at)
        .is_some_and(|(id, _)| opened_by.get(id) == Some(&opener))
    {
        at += 1;
    }
    at
}

/// A webview of a popup the page opened, or `None` if it has gone. `adopt`
/// needs the webview's own context, which only `cx.new` gives, and that has
/// no way of coming back empty handed. Nothing runs between the check and
/// the adoption, but should the popup be gone all the same, a blank page
/// stands in rather than a panic, which would abort the whole browser.
pub(super) fn adopted(
    popup: PopupId,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<Webview>> {
    Webview::can_adopt(popup).then(|| {
        cx.new(|cx| {
            Webview::adopt(popup, window, cx).unwrap_or_else(|| {
                log::warn!("a popup went away while it was being adopted");
                Webview::new(window, cx, BrowserWindow::page_options("about:blank"))
            })
        })
    })
}

impl BrowserWindow {
    pub(super) fn is_private(&self) -> bool {
        self.links.private.is_some()
    }

    /// Opens addresses from outside Orbit. Those with a space of their own go
    /// last, so the others open in the space that was showing, not in one
    /// the window changed to on the way.
    pub(super) fn open_arrivals(
        &mut self,
        mut urls: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A link from another app is something to show: a first run ends,
        // with its page left as a tab.
        self.leave_onboarding(true, window, cx);
        urls.sort_by_key(|url| routed_space(url, cx).is_some());
        let before: Vec<u64> = self.all_tabs().map(|tab| tab.id).collect();
        for url in urls {
            self.open_arrival(url, window, cx);
        }
        let new: Vec<u64> = self.all_tabs().map(|tab| tab.id).collect();
        let new = new.into_iter().filter(|id| !before.contains(id)).collect();
        self.note_launch_tabs(new, cx);
    }

    /// Opens an address from outside Orbit: in the space its site is routed
    /// to, which then shows, or else in the one showing.
    fn open_arrival(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let routed = routed_space(&url, cx);
        let space = routed.and_then(|id| self.spaces.iter().position(|space| space.id == id));
        match space.filter(|space| *space != self.current) {
            Some(space) => {
                let id = self.add_tab_in(space, url, String::new(), "world", false);
                self.enter_space(space, Some(id), window, cx);
            }
            None => self.open_tab(url, window, cx),
        }
    }

    /// Fills a new window with what it was opened for.
    pub(super) fn begin(
        &mut self,
        start: WindowStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let private = start.private.is_some();
        if let Some(store) = start.private {
            self.become_private(store);
        }
        if let Some(name) = start.agent {
            self.become_agents(name);
            self.dev_stop_agent(cx);
            self.dev_agent_tabs(window, cx);
        }
        // A profile's first window is its first run, and opens nothing yet.
        let fresh = matches!(start.opening, Opening::Home | Opening::Saved(_));
        // Never an agent's: it is the person's first run, not the agent's.
        let agent = self.is_agent();
        if !private && !agent && fresh && self.begin_onboarding(window, cx) {
            return;
        }
        let source = start.source;
        let from = source.as_ref();
        if let Some(space) = from.and_then(|source| {
            self.spaces
                .iter()
                .position(|space| space.id == source.space)
        }) {
            self.current = space;
        }
        match start.opening {
            Opening::Home => self.open_tab(home_url(), window, cx),
            Opening::Saved(saved) => {
                if !self.restore_tabs(&saved, window, cx) {
                    self.open_tab(home_url(), window, cx);
                }
            }
            Opening::Urls(urls) => {
                for url in urls {
                    let profile = from.map(|source| for_page(&url, source.profile.as_deref()));
                    let id = self.add_tab(url, String::new(), "world", false);
                    if let (Some(tab), Some(profile)) = (self.tab_mut(id), profile) {
                        tab.profile = profile;
                    }
                    self.activate(id, window, cx);
                }
            }
            Opening::Arrived(urls) => self.open_arrivals(urls, window, cx),
            Opening::Popup(popup) => {
                if let Some(webview) = adopted(popup, window, cx) {
                    let url = webview.read(cx).url();
                    let profile = from.map_or(self.space().profile.clone(), |source| {
                        source.profile.clone()
                    });
                    self.take_page(webview, url, profile, window, cx);
                }
            }
            Opening::Tab(moved) => {
                let (tab, carried) = *moved;
                let _ = self.take_tab(tab, carried, window, cx);
            }
        }
    }

    /// Nothing of the profile's shows in a private window: no pins, no
    /// favorites, and a color of its own that says where it is.
    fn become_private(&mut self, store: EphemeralStore) {
        self.links.private = Some(store);
        let hues = [(268., 0.5), (232., 0.45)];
        self.spaces = vec![Space {
            id: crate::prefs::new_space_id(),
            name: "Private".into(),
            icon: "eye-off".into(),
            theme: SpaceTheme {
                colors: hues
                    .into_iter()
                    .map(|(hue, saturation)| ThemeColor { hue, saturation })
                    .collect(),
                intensity: 0.9,
                grain: true,
            },
            tabs: Vec::new(),
            favorites: Vec::new(),
            last_active: None,
            pins_collapsed: false,
            folders: Vec::new(),
            profile: None,
        }];
        self.current = 0;
    }

    /// Makes `tab`, which comes from another window, a tab of this one, and
    /// says which.
    pub(super) fn take_tab(
        &mut self,
        mut tab: Tab,
        carried: Carried,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        tab.id = self.next_id;
        self.next_id += 1;
        if let Some(webview) = &tab.webview {
            webview.update(cx, |page, cx| page.settle_in_window(window, cx));
            Self::watch_webview(tab.id, webview, window, cx);
            Self::ask_audio_again(webview, cx);
        }
        let id = tab.id;
        let boundary = self.pinned_count();
        self.tabs_mut().insert(boundary, tab);
        if let Some(share) = carried.share {
            self.share_arrived(id, share, cx);
        }
        if let (Some(from), Some(here)) = (
            carried.from,
            window.window_handle().downcast::<BrowserWindow>(),
        ) {
            self.notifications_arrived(id, from, carried.strip, here, cx);
        }
        self.activate(id, window, cx);
        id
    }

    /// What of `tab`, on its way out of this window, goes with it.
    pub(super) fn carry_tab(&mut self, tab: &Tab, window: &Window, cx: &mut App) -> Carried {
        // The window it goes to shows it: a video this one floated goes back.
        if self.floated.remove(&tab.id) {
            if let Some(webview) = &tab.webview {
                webview.read(cx).unfloat_video();
            }
        }
        Carried {
            from: window
                .window_handle()
                .downcast::<BrowserWindow>()
                .map(|handle| (handle, tab.id)),
            share: self.share_leaving(tab.id, tab.webview.as_ref(), cx),
            strip: self.strip_leaving(tab.id),
        }
    }

    /// Gives a page from elsewhere a tab of its own, showing, and says which.
    pub(super) fn take_page(
        &mut self,
        webview: Entity<Webview>,
        url: String,
        profile: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.add_tab(url, String::new(), "world", false);
        webview.update(cx, |page, cx| page.settle_in_window(window, cx));
        Self::watch_webview(id, &webview, window, cx);
        Self::ask_audio_again(&webview, cx);
        if let Some(tab) = self.tab_mut(id) {
            tab.webview = Some(webview);
            tab.profile = profile;
        }
        self.activate(id, window, cx);
        id
    }

    /// The profile a page of tab `id` is in.
    fn tab_profile(&self, id: u64) -> Option<String> {
        self.all_tabs()
            .find(|tab| tab.id == id)
            .map_or(self.space().profile.clone(), |tab| tab.profile.clone())
    }

    /// A new tab under `opener`, in the opener's space and `profile`, which a
    /// favorite or a page in a little window need not share with the space
    /// showing. Not loaded.
    fn add_tab_under(&mut self, opener: u64, url: String, profile: Option<String>) -> u64 {
        let profile = for_page(&url, profile.as_deref());
        let id = self.add_tab(url, String::new(), "world", false);
        let Some(index) = self.index_of(id) else {
            return id;
        };
        let mut tab = self.tabs_mut().remove(index);
        tab.profile = profile;
        let space = self
            .find_tab(opener)
            .map_or(self.current, |(space, _)| space);
        let slots: Vec<_> = self.spaces[space]
            .tabs
            .iter()
            .map(|tab| (tab.id, tab.pinned))
            .collect();
        let at = under_opener(&slots, opener, &self.links.opened_by);
        self.spaces[space].tabs.insert(at, tab);
        self.links.opened_by.insert(id, opener);
        // A page's own new tab, in an agent's window: the row shows from two.
        if self.is_agent() {
            self.agent_row_check();
        }
        id
    }

    /// A new window for what this one was asked to open. A private window's
    /// pages stay private, and keep to its store.
    fn open_window_for(
        &self,
        opening: Opening,
        source: Source,
        place: Option<(Bounds<Pixels>, Option<DisplayId>)>,
        cx: &mut App,
    ) {
        let start = WindowStart {
            opening,
            private: self.links.private.clone(),
            agent: None,
            bounds: place.map(|(bounds, _)| bounds),
            display: place.and_then(|(_, display)| display),
            source: Some(source),
        };
        crate::open_window(start, cx);
    }

    /// Sends a tab off to a new window of its own, at `bounds`.
    pub(super) fn open_window_with_tab(
        &self,
        tab: Tab,
        carried: Carried,
        bounds: Bounds<Pixels>,
        display: Option<DisplayId>,
        cx: &mut App,
    ) {
        let source = Source {
            space: self.space().id,
            profile: tab.profile.clone(),
        };
        let opening = Opening::Tab(Box::new((tab, carried)));
        self.open_window_for(opening, source, Some((bounds, display)), cx);
    }

    /// Where a page's new window comes from: its tab's space, or the one
    /// showing for a page with no tab here.
    fn source(&self, tab_id: u64, profile: Option<String>) -> Source {
        let space = self
            .find_tab(tab_id)
            .map_or(self.current, |(space, _)| space);
        Source {
            space: self.spaces[space].id,
            profile,
        }
    }

    pub(super) fn open_from_page(
        &mut self,
        tab_id: u64,
        url: &str,
        disposition: Disposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.tab_profile(tab_id);
        self.open_from(tab_id, profile, url, disposition, window, cx);
    }

    /// As `open_from_page`, for a page in `profile`.
    pub(super) fn open_from(
        &mut self,
        tab_id: u64,
        profile: Option<String>,
        url: &str,
        disposition: Disposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from = self
            .all_tabs()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.url(cx))
            .unwrap_or_default();
        match page_target(url, &from) {
            Target::Tab => {}
            Target::OtherApp => {
                self.on_external_url(tab_id, url, &from, true, true, cx);
                return;
            }
            Target::Refused => {
                log::warn!("a page tried to open an address it may not in a new tab");
                log::debug!("the address refused was {url}");
                return;
            }
        }
        let disposition = self.while_onboarding(disposition);
        // A scripted popup that came this way has no size to keep, so it
        // takes a tab as before.
        match place(disposition, window.is_fullscreen() || self.is_agent()) {
            Place::Tab | Place::LittlePopup => {
                let id = self.add_tab_under(tab_id, url.to_string(), profile);
                self.activate(id, window, cx);
            }
            Place::BackgroundTab => {
                let id = self.add_tab_under(tab_id, url.to_string(), profile);
                self.load_tab(id, true, window, cx);
                cx.notify();
            }
            Place::Peek => self.open_peek(None, url, profile, window, cx),
            Place::Window => {
                let source = self.source(tab_id, profile);
                self.open_window_for(Opening::Urls(vec![url.to_string()]), source, None, cx)
            }
        }
    }

    /// Where a page's new tab, popup or window goes during a first run: in
    /// a tab behind the welcome page, as extensions' do, since nothing put
    /// in front of it or in a window of its own could be got back from.
    fn while_onboarding(&self, disposition: Disposition) -> Disposition {
        match self.is_onboarding() {
            true => Disposition::BackgroundTab,
            false => disposition,
        }
    }

    pub(super) fn adopt_popup(
        &mut self,
        tab_id: u64,
        popup: PopupId,
        url: &str,
        disposition: Disposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.tab_profile(tab_id);
        self.adopt_from(tab_id, profile, popup, url, disposition, window, cx);
    }

    /// As `adopt_popup`, for a popup of a page in `profile`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn adopt_from(
        &mut self,
        tab_id: u64,
        profile: Option<String>,
        popup: PopupId,
        url: &str,
        disposition: Disposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let disposition = self.while_onboarding(disposition);
        match place(disposition, window.is_fullscreen() || self.is_agent()) {
            Place::LittlePopup => self.open_popup_window(popup, profile, window, cx),
            Place::Peek => self.open_peek(Some(popup), url, profile, window, cx),
            Place::Window => {
                let source = self.source(tab_id, profile);
                self.open_window_for(Opening::Popup(popup), source, None, cx)
            }
            Place::Tab | Place::BackgroundTab => {
                let Some(webview) = adopted(popup, window, cx) else {
                    return;
                };
                let id = self.add_tab_under(tab_id, url.to_string(), profile);
                Self::watch_webview(id, &webview, window, cx);
                // In an agent's window the person holding a tab keeps it: a
                // page's new tab opens behind, as the agent's own do.
                let background = disposition == Disposition::BackgroundTab
                    || (self.agent_held() && !self.agent_is_paused());
                if background {
                    webview.read(cx).set_hidden(true);
                }
                if let Some(tab) = self.tab_mut(id) {
                    tab.webview = Some(webview);
                }
                if background {
                    cx.notify();
                } else {
                    self.activate(id, window, cx);
                }
            }
        }
    }

    pub(super) fn on_page_close_requested(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A first run's welcome page, closed by the page itself or from
        // outside: the run can't go on without it, so it comes back.
        let welcome = self.holds_welcome(tab_id);
        self.close_tab(tab_id, window, cx);
        if welcome && self.is_onboarding() {
            self.welcome_again(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shift_click_peeks_and_the_rest_stay_as_they_were() {
        assert_eq!(place(Disposition::NewWindow, false), Place::Peek);
        assert_eq!(place(Disposition::Popup, false), Place::LittlePopup);
        assert_eq!(place(Disposition::ForegroundTab, false), Place::Tab);
        assert_eq!(
            place(Disposition::BackgroundTab, false),
            Place::BackgroundTab
        );
    }

    #[test]
    fn nothing_peeks_over_a_fullscreen_window() {
        assert_eq!(place(Disposition::NewWindow, true), Place::Window);
        assert_eq!(place(Disposition::Popup, true), Place::Tab);
    }

    #[test]
    fn links_from_one_page_land_under_it_in_the_order_they_were_opened() {
        let tabs = [(1, true), (2, false), (3, false), (4, false), (5, false)];
        let mut opened_by = HashMap::new();
        assert_eq!(under_opener(&tabs, 3, &opened_by), 3);
        opened_by.insert(4, 3);
        opened_by.insert(5, 3);
        assert_eq!(under_opener(&tabs, 3, &opened_by), 5);
    }

    #[test]
    fn a_pinned_or_missing_opener_sends_the_tab_to_the_top_of_today() {
        let tabs = [(1, true), (2, true), (3, false)];
        let opened_by = HashMap::new();
        assert_eq!(under_opener(&tabs, 1, &opened_by), 2);
        assert_eq!(under_opener(&tabs, 99, &opened_by), 2);
    }

    #[test]
    fn a_page_only_reaches_what_it_could_open_itself() {
        assert_eq!(page_target("https://example.com", ""), Target::Tab);
        assert_eq!(page_target("HTTP://example.com", ""), Target::Tab);
        assert_eq!(page_target("about:blank", ""), Target::Tab);
        assert_eq!(page_target("file:///etc/passwd", ""), Target::Refused);
        assert_eq!(
            page_target("file:///etc/passwd", "https://example.com"),
            Target::Refused
        );
        assert_eq!(page_target("file:///a", "file:///b"), Target::Tab);
        assert_eq!(page_target("data:text/html,hi", ""), Target::Refused);
        assert_eq!(page_target("chrome://settings", ""), Target::Refused);
        assert_eq!(page_target("about:settings", ""), Target::Refused);
        assert_eq!(page_target("mailto:a@example.com", ""), Target::OtherApp);
    }

    #[test]
    fn only_an_extension_page_opens_an_extension_page() {
        let url = "chrome-extension://abc/page.html";
        assert_eq!(page_target(url, "https://example.com"), Target::Refused);
        assert_eq!(page_target(url, "chrome-extension://abc/a"), Target::Tab);
    }

    #[test]
    fn web_addresses_and_files_get_in_from_outside() {
        for url in [
            "https://example.com/a?b",
            "http://localhost:3000/",
            "file:///tmp/a.html",
        ] {
            assert_eq!(incoming_url(url).as_deref(), Some(url));
        }
        assert_eq!(
            incoming_url("example.com").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            incoming_url("/tmp/my page.html").as_deref(),
            Some("file:///tmp/my%20page.html")
        );
    }

    #[test]
    fn nothing_else_gets_in_from_outside() {
        for url in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "chrome://settings/",
            "about:blank",
            "mailto:a@example.com",
            "ftp://example.com/",
            "--some-switch",
            "",
        ] {
            assert_eq!(incoming_url(url), None, "{url}");
        }
    }

    #[test]
    fn a_file_url_keeps_its_slashes_and_encodes_the_rest() {
        assert_eq!(
            file_url(Path::new("/a b/é#.pdf")),
            "file:///a%20b/%C3%A9%23.pdf"
        );
    }
}
