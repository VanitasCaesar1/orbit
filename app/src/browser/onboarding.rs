//! A first run. The welcome page is the whole window: no sidebar, no tabs to
//! see and none of the browser's commands, until its last step is done. Then
//! the browser comes in around where it was.

use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, Instant},
};

use gpui::{Context, Window};

use super::{home_url, BrowserWindow, SidebarSlide};
use crate::settings::{self, Settings};

/// Whether a window is a first run right now. One at most: the first to open
/// on a profile that has not been through it.
static UNDER_WAY: AtomicBool = AtomicBool::new(false);
/// And whether one ever was, since the browser started.
static CLAIMED: AtomicBool = AtomicBool::new(false);
/// How many times a first run's welcome page has been brought back after a
/// crash. A page that keeps crashing is left with its card, and Reload.
static REVIVED: AtomicU32 = AtomicU32::new(0);
const REVIVALS: u32 = 3;
/// How long a crashed welcome page waits to load again: its process is
/// Orbit's own extension's, whose host page is starting again too.
const REVIVING: Duration = Duration::from_millis(600);
/// How long a first run waits for its page. It comes from the browser's own
/// extension, and a browser that cannot load that should still be a browser.
const PATIENCE: Duration = Duration::from_secs(12);
/// How long the window takes to grow into a browser's, a little over
/// macOS's own animation for it.
const GROWING: Duration = Duration::from_millis(400);
/// What a first run's one tab shows until the welcome page can load: nothing,
/// in the welcome page's own ground. The browser's extension, where that page
/// is, only loads once there is a page of some kind.
fn waiting_page() -> String {
    let ground = crate::style::onboarding_ground() >> 8;
    format!("data:text/html,<body style=\"background:%23{ground:06x}\">")
}

/// Whether a first run has the browser to itself: no other window opens.
pub fn under_way() -> bool {
    UNDER_WAY.load(Ordering::Relaxed)
}

/// The size of a first run's window, which is not the user's to change: it
/// is one page, laid out for this.
pub const WINDOW: (f32, f32) = (1000., 660.);
/// And what it grows to when the browser comes in: a new window's size.
const BROWSER_WINDOW: (f64, f64) = (1280., 860.);

/// Whether the next window to open will be a first run, so that it can be
/// made the size of one.
pub fn is_next() -> bool {
    !settings::current().onboarded && !CLAIMED.load(Ordering::Relaxed)
}

impl BrowserWindow {
    /// Makes this window a first run, if the profile has not had one. Its
    /// one tab is empty: the welcome page comes when there is somewhere to
    /// load it from (`on_core_ready` in pages.rs).
    pub(super) fn begin_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if settings::current().onboarded || CLAIMED.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.onboarding = true;
        // Not only undrawn: put away. What goes with a sidebar that is out,
        // like the strip down the window's left that takes dropped links,
        // would otherwise lie over the page and take its clicks.
        self.show_sidebar = false;
        UNDER_WAY.store(true, Ordering::Relaxed);
        // A first run's window gone some other way than its last step, as
        // by Close Window, takes the first run with it: what holds back
        // until it is done would otherwise hold back for good.
        cx.on_release(|this, cx| {
            if this.onboarding {
                UNDER_WAY.store(false, Ordering::Relaxed);
                cx.defer(super::extensions::drop_held);
            }
        })
        .detach();
        crate::window_chrome::hold_size(window, Some((WINDOW.0 as f64, WINDOW.1 as f64)));
        self.open_tab(waiting_page(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PATIENCE).await;
            this.update_in(cx, |this, window, cx| {
                if this.onboarding && this.is_waiting(cx) {
                    log::warn!("the welcome page never came: on with the browser");
                    this.leave_onboarding(false, window, cx);
                }
            })
            .ok();
        })
        .detach();
        true
    }

    pub(super) fn is_onboarding(&self) -> bool {
        self.onboarding
    }

    /// Whether the tab showing is still the empty one a first run starts on.
    fn is_waiting(&self, cx: &gpui::App) -> bool {
        self.active_tab()
            .is_none_or(|tab| tab.url(cx).starts_with("data:"))
    }

    /// The welcome page, in a first run's one tab.
    pub(super) fn show_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.active_webview().filter(|_| self.is_waiting(cx));
        // Dev tool: ORBIT_DEV_WELCOME=<step> opens it at that step (`import`,
        // `default`, `extras`, `usage` or `done`), for a look at one with no
        // pointer to press the buttons before it.
        let step = crate::dev::var("ORBIT_DEV_WELCOME").ok();
        let step = step.filter(|step| step.bytes().all(|byte| byte.is_ascii_lowercase()));
        let base = crate::extensions::page_url("welcome");
        let url = base
            .clone()
            .map(|url| step.map_or(url.clone(), |step| format!("{url}#{step}")));
        match (page, url) {
            (Some(page), Some(url)) => {
                // The welcome page is all there is: nothing takes it
                // elsewhere, reloads it or goes back from it to the empty
                // page before, until the run is done. See `let_go`.
                page.read(cx).hold_in_place(base);
                page.read(cx).load_url(&url);
            }
            _ => self.open_own_page("welcome", window, cx),
        }
    }

    /// The welcome page's process ended. It is all a first run has, with no
    /// way to the crash card's Reload but the card, so it loads again by
    /// itself, a few times at most.
    pub(super) fn welcome_crashed(&mut self, id: u64, cx: &mut Context<Self>) {
        if REVIVED.fetch_add(1, Ordering::Relaxed) >= REVIVALS {
            log::warn!("the welcome page keeps crashing: leaving it to its card");
            return;
        }
        log::warn!("the welcome page crashed: loading it again");
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REVIVING).await;
            this.update(cx, |this, cx| {
                if this.is_onboarding() {
                    this.reload_crashed(id, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The welcome page again, in a tab of its own, for one that was closed
    /// before its run was done. It starts over: its steps lived in it.
    pub(super) fn welcome_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = crate::extensions::page_url("welcome") else {
            return self.leave_onboarding(false, window, cx);
        };
        let id = self.add_tab(url.clone(), String::new(), "world", false);
        self.activate(id, window, cx);
        if let Some(page) = self.active_webview() {
            page.read(cx).hold_in_place(Some(url));
        }
    }

    /// The welcome page's last button, and whether ads were asked to be
    /// blocked on the way. On a first run the browser comes in; in a tab, as
    /// the page is when it is opened again later, the tab closes.
    pub(super) fn finish_welcome(
        &mut self,
        block_ads: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        mark_onboarded();
        let welcome = crate::extensions::page_url("welcome");
        let done: Vec<u64> = self
            .all_tabs()
            .filter(|tab| {
                let url = tab.url(cx);
                welcome.as_deref().is_some_and(|page| url.starts_with(page))
            })
            .map(|tab| tab.id)
            .collect();
        let first_run = self.onboarding;
        if first_run {
            self.open_tab(home_url(), window, cx);
        }
        if block_ads {
            self.add_blocker(cx);
        }
        for id in done {
            self.close_tab(id, window, cx);
        }
        if first_run {
            self.reveal(window, cx);
        }
    }

    /// Adds uBlock Origin Lite from the Web Store with no further asking: the
    /// welcome page asked. If it cannot be fetched, says so, and where to get
    /// it later.
    fn add_blocker(&mut self, cx: &mut Context<Self>) {
        let blocker = vec![crate::extensions::UBLOCK_LITE.to_string()];
        let Some(fetching) = super::extensions::import_from_store(blocker, cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let (added, failed) = fetching.await;
            if failed.is_empty() {
                // Said here, the install itself being quiet when asked for.
                if added > 0 {
                    this.update(cx, |this, cx| {
                        this.show_toast("Added uBlock Origin Lite", cx)
                    })
                    .ok();
                }
                return;
            }
            log::warn!("could not add the ad blocker: {failed:?}");
            this.update(cx, |this, cx| {
                let later = "The ad blocker could not be added. Try Block Ads in the command bar.";
                this.show_toast(later, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Ends a first run early, with the welcome page left as a tab if it is
    /// there: something else has to be shown, or it never came. `done` says
    /// whether that was the profile's one first run.
    pub(super) fn leave_onboarding(
        &mut self,
        done: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.onboarding {
            return;
        }
        if done {
            mark_onboarded();
        }
        self.let_go(cx);
        // The empty tab becomes the first tab anyone would have.
        match self.active_webview().filter(|_| self.is_waiting(cx)) {
            Some(page) => page.read(cx).load_url(&home_url()),
            None if self.active.is_none() => self.open_tab(home_url(), window, cx),
            None => {}
        }
        self.reveal(window, cx);
    }

    /// The browser, from having been only a page: the window grows to a
    /// browser's size and can be resized again, the sidebar slides in with
    /// the traffic lights on it, and the page makes room.
    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.let_go(cx);
        self.onboarding = false;
        self.show_sidebar = true;
        UNDER_WAY.store(false, Ordering::Relaxed);
        // Once it has grown, so that popups are placed by the window it is
        // now, and since the hubs reach back into it.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GROWING).await;
            // Closed meanwhile: nothing to place them by, so turned down.
            let gone = this.upgrade().is_none();
            cx.update(|cx| match gone {
                true => super::extensions::drop_held(cx),
                false => super::extensions::after_onboarding(cx),
            });
        })
        .detach();
        crate::window_chrome::hold_size(window, None);
        crate::window_chrome::grow_to(window, BROWSER_WINDOW.0, BROWSER_WINDOW.1);
        self.dock_slide = Some(SidebarSlide {
            start: Instant::now(),
            from: 0.,
        });
        self.start_sidebar_slide(0., cx);
    }
}

impl BrowserWindow {
    /// Lets the pages of a first run go where they will again, the welcome
    /// page among them, now that it is over.
    fn let_go(&self, cx: &gpui::App) {
        for tab in self.all_tabs() {
            if let Some(page) = &tab.webview {
                page.read(cx).hold_in_place(None);
            }
        }
    }
}

fn mark_onboarded() {
    let current = settings::current();
    if !current.onboarded {
        settings::set(Settings {
            onboarded: true,
            ..(*current).clone()
        });
    }
}
