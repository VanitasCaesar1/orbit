//! One browser window: the glass sidebar, the page card, and the overlays
//! that float over it (command bar, find bar, toasts).
//!
//! Tabs follow Arc's model. Pinned tabs live at the top of the sidebar and
//! survive Cmd-W, which only unloads them. Everything else is a "Today" tab,
//! newest first, and Cmd-Shift-K clears them all. Favorites are pinned tabs
//! that belong to no space: a grid of icons above the space, the same in all
//! of them.
//!
//! Spaces do too: each has its own pinned tabs and Today, a name, an icon and
//! a color that tints the window. The switcher at the bottom of the sidebar,
//! Ctrl-1 through Ctrl-9, Cmd-Opt-Left and Right, and a two-finger swipe over
//! the sidebar move between them; dropping a tab on a space's icon moves it
//! there.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::Pixels;
use gpui::{
    div, linear_color_stop, linear_gradient, point, prelude::*, px, relative, rgb, rgba, size,
    Animation, AnimationExt, AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, Div,
    DragMoveEvent, ElementId, Entity, FocusHandle, Focusable, FontWeight, HighlightStyle,
    ImageSource, InteractiveElement, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, RenderImage, Role, ScrollWheelEvent, SharedString, Stateful, StyledText,
    Subscription, Task, TouchPhase, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle,
    WindowKind, WindowOptions,
};
use gpui_cef::{CrashKind, EditCommand, Webview, WebviewOptions, Zoom};

use crate::{
    actions::*,
    command_bar::{CommandBar, CommandBarEvent, TabEntry},
    style::*,
    url::{display_host, host_range, own_page, site_start},
};

mod agent;
pub(crate) mod agent_tabs;
mod audio;
mod downloads_ui;
mod engines;
mod extensions;
mod external;
mod folders;
mod fullscreen;
mod idle;
mod import;
mod links;
mod little;
mod meeting;
mod move_offer;
mod notice;
mod notifications;
mod onboarding;
mod page_events;
mod page_requests;
mod page_ui;
mod pages;
mod passwords;
mod pip;
pub mod profiles;
mod rename;
mod session;
mod settings_window;
mod share;
mod shared;
mod site_info;
mod space_dialog;
mod split;
mod tabdrag;
mod unread;

pub(crate) use agent::{Go, Grant, GLIDE};
pub(crate) use extensions::{eval_in_core_of, profile_key};
pub(crate) use links::frontmost_window;
pub use links::{has_window, open_or_bring_back, open_urls, Arrivals, WindowStart};
pub use little::restore as restore_little;
pub use notifications::start as start_notifications;
pub use onboarding::{
    is_next as onboarding_is_next, under_way as onboarding_under_way, WINDOW as ONBOARDING_WINDOW,
};
pub use page_events::on_runtime_event;
pub(crate) use pages::send_downloads_to_page;
pub use session::{
    agent_place, finish_session, init, launch_links_opened, note_came_back, restore_asleep,
    restored_place,
};

/// Every space's id and name, in sidebar order.
pub fn space_names(cx: &App) -> Vec<(u64, String)> {
    shared::SharedSpaces::names(cx)
}

/// The page a new window or tab opens on: the chosen search engine's.
fn home_url() -> String {
    crate::settings::current().engine().home_url().to_string()
}

struct Tab {
    id: u64,
    pinned: bool,
    icon: &'static str,
    /// Where the tab points while it has no webview, and where a pinned tab
    /// or favorite goes back to when it is closed.
    url: String,
    title: String,
    /// What it has been renamed to, shown in place of the page's title.
    name: Option<String>,
    /// `None` until the tab is first opened, and again after a pinned tab is
    /// closed or a tab goes to sleep. Only loaded tabs cost a renderer process.
    webview: Option<Entity<Webview>>,
    /// The last icon the page showed. Kept after a pinned tab unloads, so its
    /// row keeps its icon.
    favicon: Option<Arc<RenderImage>>,
    /// Where a pinned tab had got to when it went to sleep. `url` stays where
    /// it was pinned.
    resume_url: Option<String>,
    /// When the tab was last showing, in seconds since the epoch.
    last_used: u64,
    /// The page's process died, and the page has not been reloaded since.
    crashed: Option<CrashKind>,
    /// The folder it is in, in its space. Only ever set on pinned tabs.
    folder: Option<u64>,
    /// The profile it loads in: its space's, or the one a favorite came with.
    /// `None` is the main one.
    profile: Option<String>,
}

impl Tab {
    /// A tab with no page yet.
    fn unloaded(id: u64, url: String, title: String, pinned: bool) -> Self {
        Self {
            id,
            pinned,
            icon: "world",
            url,
            title,
            name: None,
            webview: None,
            favicon: None,
            resume_url: None,
            last_used: crate::session::unix_now(),
            crashed: None,
            folder: None,
            profile: None,
        }
    }

    /// The tab as it is kept once closed: where its page had got to and what
    /// it was called, without the page.
    fn without_its_page(self, cx: &App) -> Self {
        let url = self.url(cx);
        let title = self.title(cx);
        // A pin keeps the address it is pinned to, and goes back to where it
        // was from there.
        let (url, resume_url) = if self.pinned {
            let moved = (url != self.url).then_some(url);
            (self.url.clone(), moved)
        } else {
            (url, None)
        };
        Self {
            url,
            title,
            resume_url,
            webview: None,
            crashed: None,
            ..self
        }
    }

    fn url(&self, cx: &App) -> String {
        self.webview
            .as_ref()
            .map(|webview| webview.read(cx).url())
            .filter(|url| !url.is_empty())
            .or_else(|| self.resume_url.clone())
            .unwrap_or_else(|| self.url.clone())
    }

    fn title(&self, cx: &App) -> String {
        let live = self
            .webview
            .as_ref()
            .map(|webview| webview.read(cx).title());
        live.filter(|title| !title.is_empty())
            .or_else(|| Some(self.title.clone()).filter(|title| !title.is_empty()))
            .unwrap_or_else(|| display_host(&self.url(cx)))
    }

    /// What the sidebar calls it: its own name if it was given one, and the
    /// page's title otherwise.
    fn label(&self, cx: &App) -> String {
        self.name.clone().unwrap_or_else(|| self.title(cx))
    }
}

/// A space, as in Arc: its own pinned tabs and Today, and a name, an icon and
/// a color that tints the window while it shows.
struct Space {
    /// The same in every window and across launches.
    id: u64,
    name: String,
    /// A Tabler icon's name (always ASCII), an emoji, or empty for a plain
    /// dot.
    icon: String,
    theme: SpaceTheme,
    /// Pinned tabs first, then Today's newest first: the sidebar order, which
    /// is also what Cmd-1 through Cmd-9 count through.
    tabs: Vec<Tab>,
    /// Its favorites: pinned tabs shown as a grid of icons above the rest.
    favorites: Vec<Tab>,
    /// The tab that showed when the space was left, shown again on return.
    last_active: Option<u64>,
    /// The pinned section is folded away, all but the tab showing.
    pins_collapsed: bool,
    /// The folders its pinned tabs are in.
    folders: Vec<folders::Folder>,
    /// The profile its tabs sign in with. `None` is the main one.
    profile: Option<String>,
}

impl Space {
    fn pinned_count(&self) -> usize {
        self.tabs.iter().take_while(|tab| tab.pinned).count()
    }
}

/// The Tabler icons a space can have, offered in the space editor.
const SPACE_SYMBOLS: &[&str] = &[
    "home",
    "briefcase",
    "code-circle-2",
    "palette",
    "book",
    "school",
    "flask",
    "chart-bar",
    "pencil",
    "users",
    "device-gamepad-2",
    "music",
    "device-tv",
    "camera",
    "plane",
    "shopping-cart",
    "coffee",
    "heart",
    "plant",
    "paw",
    "ball-football",
    "rocket",
    "bulb",
    "moon",
];

/// The art a space's icon is drawn with: the filled-in one of the same
/// name, which every one of `SPACE_SYMBOLS` has. Tabler has none for a few
/// of them, and those are filled icons of the same thing under another
/// name: a person for people, headphones for music, a mug for coffee, a
/// seedling for the plant, a trophy for the ball, a flame for the rocket, an
/// area chart for the bars.
fn filled_symbol(icon: &str) -> String {
    if SPACE_SYMBOLS.contains(&icon) {
        format!("{icon}-filled")
    } else {
        icon.to_string()
    }
}

/// Whether a space's icon is one of `SPACE_SYMBOLS` rather than an emoji.
fn is_symbol(icon: &str) -> bool {
    !icon.is_empty() && icon.is_ascii() && custom_icon(icon).is_none()
}

/// What a space's icon is called when it is an SVG someone uploaded: the
/// file in [`crate::assets::SPACE_ICON_DIR`], shown in greys, or in its own
/// colors with the second prefix.
const CUSTOM_ICON: &str = "svg:";
const CUSTOM_ICON_IN_COLOR: &str = "svg-color:";

/// An uploaded icon's file, and whether it keeps its colors.
fn custom_icon(icon: &str) -> Option<(&str, bool)> {
    let (name, in_color) = match icon.strip_prefix(CUSTOM_ICON_IN_COLOR) {
        Some(name) => (name, true),
        None => (icon.strip_prefix(CUSTOM_ICON)?, false),
    };
    crate::assets::is_space_icon_name(name).then_some((name, in_color))
}

/// The biggest SVG taken as a space icon.
const MAX_SPACE_ICON: usize = 512 * 1024;

/// The emoji a space can have, offered in the space editor.
const SPACE_ICONS: &[&str] = &[
    "🏠", "💼", "🎨", "📚", "🎮", "🧪", "✈️", "🎵", "💡", "🌱", "⭐", "🔥", "🛒", "🍿", "🚀",
];

/// How many favorites fit in a row, and how tall their tiles are.
const FAVORITE_COLUMNS: usize = 4;
const FAVORITE_HEIGHT: f32 = 44.;
/// How wide a tab's right-click menu is.
const TAB_MENU_WIDTH: f32 = 188.;

/// How long switching spaces takes: the window's color blends and the new
/// space's tabs slide in.
const SPACE_SWITCH: Duration = Duration::from_millis(280);
/// A space's icon in the switcher, and the gap to the next one.
const SPACE_ICON: f32 = 28.;
const SPACE_ICON_GAP: f32 = 2.;
/// How long the pointer rests on a space's icon before its name shows.
const SPACE_TIP_WAIT: Duration = Duration::from_millis(350);
/// How far the new space's tabs slide in from.
const SPACE_SLIDE_DISTANCE: f32 = 56.;
/// How far a swipe has to go to move to the next space when it is let go.
const SWIPE_THRESHOLD: f32 = 64.;
/// How far a swipe moves before it is known to be sideways or up and down.
const SWIPE_DECIDE: f32 = 8.;

/// A space switch in progress: the colors it blends from and how far off its
/// tabs start.
struct SpaceSwitch {
    start: Instant,
    from_theme: SpaceTheme,
    from_offset: f32,
}

/// A two-finger swipe over the sidebar, from touch down to lift off.
#[derive(Clone, Copy)]
enum Swipe {
    /// Not far enough yet to tell which way it goes.
    Undecided { x: f32, y: f32 },
    /// Sideways: the tabs follow the fingers by this much.
    Sideways(f32),
    /// Up and down, which is not a space switch.
    Vertical,
}

/// Logs how long it has been since the last frame of an animation, for
/// RUST_LOG=perf=debug.
fn perf_frame(what: &str) {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    if !log::log_enabled!(target: "perf", log::Level::Debug) {
        return;
    }
    let now = Instant::now();
    if let Ok(mut last) = LAST.lock() {
        if let Some(gap) = last.map(|last| now - last) {
            log::debug!(target: "perf", "{what} frame after {:.1}ms", gap.as_secs_f32() * 1000.);
        }
        *last = Some(now);
    }
}

/// How far from `start` an animation of `duration` is, eased, or `None` once
/// it is over.
fn eased_since(start: Instant, duration: Duration) -> Option<f32> {
    let t = start.elapsed().as_secs_f32() / duration.as_secs_f32();
    (t < 1.).then(|| ease_out_cubic(t))
}

/// How narrow and how wide the sidebar can be dragged.
const SIDEBAR_MIN_WIDTH: f32 = 200.;
const SIDEBAR_MAX_WIDTH: f32 = 400.;
/// The sidebar never gets so wide that the page is narrower than this.
const PAGE_MIN_WIDTH: f32 = 400.;
/// Space between the sidebar's content and its edge.
/// How long Reload's arrow takes to turn a little way and come back when
/// pressed, and how far it turns: this much of a whole turn, to the right.
const RELOAD_NUDGE: Duration = Duration::from_millis(480);
const RELOAD_NUDGE_TURN: f32 = 0.2;

/// How far through its nudge Reload's arrow is turned, from not at all to
/// all the way and back: out quickly, over the first third, and back gently.
fn nudge(along: f32) -> f32 {
    const OUT: f32 = 0.32;
    if along < OUT {
        1. - (1. - along / OUT).powi(3)
    } else {
        let back = (along - OUT) / (1. - OUT);
        1. - back * back * (3. - 2. * back)
    }
}
const SIDEBAR_RIGHT_PADDING: f32 = 4.;
/// Space between the sidebar's edge and the page card.
const PAGE_GAP: f32 = 6.;

/// The address pill's hover group: what shows only while the pointer is on
/// the pill belongs to it.
pub(in crate::browser) const ADDRESS_GROUP: &str = "address";

/// How close to the window's left edge the pointer has to be to peek.
const PEEK_EDGE: f32 = 16.;
/// How long the pointer rests on the edge before the sidebar peeks out.
const PEEK_OPEN_DELAY: Duration = Duration::from_millis(90);
/// How long after the pointer leaves a peeking sidebar it goes away.
const PEEK_CLOSE_DELAY: Duration = Duration::from_millis(150);

/// How far the peeking sidebar floats in from the window's edges.
const FLOATING_SIDEBAR_INSET: f32 = 8.;
/// How round the peeking sidebar's corners are.
pub(in crate::browser) const FLOATING_SIDEBAR_RADIUS: f32 = 12.;
/// How long the peeking sidebar takes to float in.
pub(crate) const PEEK_SLIDE_IN: Duration = Duration::from_millis(210);
/// How long it takes to go away again: sooner, as nobody is waiting for it.
const PEEK_SLIDE_OUT: Duration = Duration::from_millis(140);
/// How much of the page shows through the peeking sidebar: none, as text
/// under the tabs made both hard to read.
const FLOATING_SIDEBAR_PAGE_OPACITY: f32 = 0.;

/// The page's margin from the window's edges while the sidebar is out.
const PAGE_MARGIN: f32 = 10.;
/// How round the page's corners are while the sidebar is out.
const PAGE_RADIUS: f32 = 12.;

/// How long the sidebar takes to slide in or out.
const SIDEBAR_SLIDE: Duration = Duration::from_millis(260);

/// A sidebar slide in progress. `from` is where it started, so toggling again
/// mid-slide reverses smoothly from wherever it is.
struct SidebarSlide {
    start: Instant,
    from: f32,
}

/// The peeking sidebar floating in: it sets off gently, where an ease-out
/// would jump a tenth of the way in its first frame, and lands softly.
pub(crate) fn ease_peek_in(t: f32) -> f32 {
    cubic_bezier(0.25, 0.1, 0., 1., t)
}

/// And floating out: it gathers speed on its way off the window.
fn ease_peek_out(t: f32) -> f32 {
    cubic_bezier(0.4, 0., 1., 1., t)
}

/// CSS's `cubic-bezier(x1, y1, x2, y2)` at `t`, both from 0 to 1.
fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    // The curve at `s`, for control points 0, `a`, `b` and 1.
    let at = |a: f32, b: f32, s: f32| {
        let r = 1. - s;
        3. * r * r * s * a + 3. * r * s * s * b + s * s * s
    };
    // Which `s` puts the curve at `t` across: halving finds it to well under
    // a pixel of slide.
    let (mut low, mut high) = (0., 1.);
    for _ in 0..20 {
        let middle = (low + high) / 2.;
        if at(x1, x2, middle) < t {
            low = middle;
        } else {
            high = middle;
        }
    }
    at(y1, y2, (low + high) / 2.)
}

/// Fast out of the gate, gentle at the end.
fn ease_out_cubic(t: f32) -> f32 {
    1. - (1. - t).powi(3)
}

/// Where the sidebar is being drawn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarLayout {
    /// Beside the page, under the traffic lights.
    Window,
    /// Beside the page in fullscreen, which has no traffic lights.
    Fullscreen,
}

/// A tab that was taken out of the sidebar, and where it was, so that Cmd-Z
/// can put it back there.
struct ClosedTab {
    /// The tab without its page. Its id is not used again.
    tab: Tab,
    /// The id of the space it was in.
    space: u64,
    /// Among the space's favorites, not its tabs.
    favorite: bool,
    /// Where it was in that list.
    index: usize,
}

/// How many closes Cmd-Z goes back through.
const UNDO_CLOSED_KEPT: usize = 30;

/// Closes a panel window laid over the browser window (the command bar).
fn close_overlay(overlay: gpui::AnyWindowHandle, cx: &mut App) {
    overlay
        .update(cx, |_, window, _| window.remove_window())
        .ok();
}

/// A tab being dragged in the sidebar, and the preview that follows the
/// pointer.
#[derive(Clone)]
struct DraggedTab {
    id: u64,
    title: SharedString,
    icon: &'static str,
    favicon: Option<Arc<RenderImage>>,
    /// The color of the space it comes from, which it wears.
    ground: u32,
    /// Set while the row it is held over offers to split with it: then it
    /// fades, so the row's offer can be read through it.
    joining: std::rc::Rc<std::cell::Cell<bool>>,
}

/// The size of the preview that follows the pointer.
const DRAGGED_TAB_SIZE: (f32, f32) = (220., 34.);
const DRAGGED_TAB_RADIUS: f32 = 10.;

impl Render for DraggedTab {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // A piece of its space, as the sidebar it came out of is.
        div()
            .bg(rgba(self.ground << 8 | 0xff))
            .border_1()
            .border_color(rgba(colors().stroke))
            .shadow(vec![edge_highlight()])
            .when(self.joining.get(), |tab| tab.opacity(0.45))
            .flex()
            .items_center()
            .gap_2()
            .w(px(DRAGGED_TAB_SIZE.0))
            .h(px(DRAGGED_TAB_SIZE.1))
            .px_2()
            .rounded(px(DRAGGED_TAB_RADIUS))
            .text_sm()
            .text_color(rgba(colors().text))
            .child(match &self.favicon {
                Some(favicon) => gpui::img(ImageSource::Render(favicon.clone()))
                    .size(px(16.))
                    .rounded(px(3.))
                    .into_any_element(),
                None => icon(self.icon, rgba(colors().text)).into_any_element(),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(self.title.clone()),
            )
    }
}

/// Where a dragged tab goes when the pointer is over something in the
/// sidebar. Tabs reorder live while dragging, the way Arc's do.
#[derive(Clone, Copy)]
enum DropSlot {
    /// Take this tab's place, and its section.
    Tab(u64),
    /// Take this favorite's place.
    Favorite(u64),
    /// The end of the favorites.
    FavoritesEnd,
    /// The end of this folder, pinning the tab if it was not.
    Folder(u64),
    /// The top of the pinned tabs.
    PinnedStart,
    /// The bottom of the pinned tabs, outside every folder.
    PinnedEnd,
    /// The top of Today.
    TodayStart,
    /// The bottom of Today.
    TodayEnd,
}
/// A row in a right-click menu. `danger` turns it red under the pointer; gpui
/// allows one hover style per element, so it is part of the one set here.
fn menu_item(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    danger: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::MenuItem)
        .aria_label(label)
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(30.))
        .pl_2()
        .pr_3()
        .rounded(px(8.))
        .text_sm()
        .cursor_pointer()
        .hover(move |style| {
            let style = style.bg(rgba(colors().glass_hover));
            if danger {
                style.text_color(rgba(colors().danger))
            } else {
                style
            }
        })
        .child(icon(icon_name, rgba(colors().text_dim)))
        .child(div().min_w_0().truncate().child(label))
}

/// The find bar's text. It collects keys by hand and its selection is all or
/// nothing: after Cmd-F or Cmd-A the next keystroke replaces everything.
struct LineEdit {
    text: String,
    all_selected: bool,
}

enum EditOutcome {
    Edited,
    Submit { reverse: bool },
    Cancel,
    Ignored,
}

impl LineEdit {
    fn new(text: String, all_selected: bool) -> Self {
        Self { text, all_selected }
    }

    fn insert(&mut self, input: &str) {
        if self.all_selected {
            self.text.clear();
            self.all_selected = false;
        }
        // Pasting a multi-line string into a one-line field joins it up.
        self.text.extend(
            input
                .chars()
                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c }),
        );
    }

    fn handle_key(&mut self, keystroke: &Keystroke) -> EditOutcome {
        match keystroke.key.as_str() {
            "enter" => {
                return EditOutcome::Submit {
                    reverse: keystroke.modifiers.shift,
                }
            }
            "escape" => return EditOutcome::Cancel,
            "backspace" => {
                if self.all_selected {
                    self.text.clear();
                    self.all_selected = false;
                } else {
                    self.text.pop();
                }
                return EditOutcome::Edited;
            }
            _ => {}
        }
        // Shortcuts such as Cmd-A are not text input.
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return EditOutcome::Ignored;
        }
        match keystroke.key_char.as_deref() {
            Some(input) => {
                self.insert(input);
                EditOutcome::Edited
            }
            None => EditOutcome::Ignored,
        }
    }
}

pub struct BrowserWindow {
    /// Opened ahead of the engine, with nothing in it yet: see
    /// [`Self::waiting`]. Until [`Self::open`] has run it has no spaces and
    /// draws nothing.
    opening: bool,
    /// A first run: the welcome page is the whole window, a small one with
    /// no sidebar, no traffic lights and no commands, until its last step is
    /// done. See `onboarding.rs`.
    onboarding: bool,
    /// Never empty, once the window is open.
    spaces: Vec<Space>,
    /// The space showing, as an index into `spaces`.
    current: usize,
    /// The tab showing. Always in the current space.
    active: Option<u64>,
    /// Tab ids, most recently used first. Ctrl-Tab flips between the first two.
    recent: Vec<u64>,
    /// Closed tabs, most recent last, for Cmd-Shift-T.
    closed: Vec<(String, String)>,
    /// What Cmd-Z puts back, the last thing closed last. Each is what one
    /// act took out of the sidebar: a tab, or all the tabs a Clear did.
    undo_closed: Vec<Vec<ClosedTab>>,
    next_id: u64,

    /// The command bar's window, while it is open.
    command_bar: Option<(WindowHandle<CommandBar>, Subscription)>,
    /// A command bar that has been used and is on its way out: the browser
    /// has moved on, and its window closes when it says it is gone.
    leaving_command_bar: Option<(WindowHandle<CommandBar>, Subscription)>,
    /// The address field is not drawn: the command bar has come out of it
    /// and lies over it, and the field's edge would show around the bar's.
    address_hidden: bool,
    find: Option<LineEdit>,
    find_focus: FocusHandle,
    root_focus: FocusHandle,
    /// The current space's name while its editor is open.
    /// The space whose menu is open, from a right-click on its icon.
    space_menu: Option<usize>,
    /// The space whose name shows above its icon, once the pointer has
    /// rested there, and the wait before it does.
    space_tip: Option<usize>,
    space_tip_wait: Option<Task<()>>,
    /// The tab whose right-click menu is open, and where it was clicked.
    tab_menu: Option<(u64, gpui::Point<Pixels>)>,
    /// The tab row under the pointer.
    hovered_tab: Option<u64>,
    space_switch: Option<SpaceSwitch>,
    swipe: Option<Swipe>,
    /// A swipe that was let go short of switching, springing back.
    swipe_release: Option<SidebarSlide>,

    show_sidebar: bool,
    /// The sidebar is hidden but floating over the page for now, because the
    /// pointer went to the window's left edge.
    peeking: bool,
    /// A pending peek in or out (see `peek_on_mouse_move`).
    peek_task: Option<Task<()>>,
    /// The width the sidebar was dragged to, and is saved at.
    sidebar_width: f32,
    /// The width it is drawn at: the dragged width, narrowed when the window
    /// is too small to also give the page `PAGE_MIN_WIDTH`. Set each render.
    visible_sidebar_width: f32,
    traffic_lights_hidden: bool,
    /// How far the traffic lights are drawn off their place, riding with
    /// the sidebar, and how solid.
    traffic_lights_at: (f32, f32),
    /// How far the sidebar is inset from the window's top left corner while
    /// it floats, so its top strip can keep the traffic lights, which stay
    /// put, centered. Set each render.
    sidebar_inset: f32,
    /// While the sidebar's edge is being dragged: how far right of the
    /// sidebar's width the pointer grabbed it, so the edge stays under it.
    sidebar_drag: Option<f32>,
    /// The tab being dragged in the sidebar, shown faded in its new place.
    dragging_tab: Option<u64>,
    /// How far the sidebar is out, moving: kept open or peeking.
    sidebar_slide: Option<SidebarSlide>,
    /// How much room the page makes for the sidebar, moving: only when it is
    /// kept open. A peeking sidebar floats over the page instead.
    dock_slide: Option<SidebarSlide>,
    /// A windowed page held at its widest while the sidebar slides, so it
    /// moves instead of relaying out every frame.
    held_page: Option<Entity<Webview>>,
    toast: Option<SharedString>,
    /// Bumped per toast, so an old toast's timer cannot hide a newer one.
    toast_generation: u64,
    /// Calls in progress, and the one shown in the sidebar.
    calls: meeting::Calls,
    /// Who page scripts have said hello from.
    /// Sites waiting on the strip about notifications.
    asking: notifications::Asking,
    /// What is being shared, and the picker for it.
    sharing: share::Sharing,
    /// Store pages whose install button is ours.
    store_pages: extensions::StorePages,
    /// What pages show in the chrome: strips, sound, the site info popover.
    page_ui: page_ui::PageUi,
    /// The puzzle button's list of extensions is open.
    extensions_open: bool,
    /// When that list last closed: a press on the button closes it first, and
    /// must not then open it again.
    extensions_closed: Option<Instant>,
    /// The dialog a space is made or changed in, while it is open.
    space_dialog: Option<space_dialog::OpenDialog>,
    /// When Reload was last pressed, and which press that was: its arrow
    /// is nudged round and back from then.
    reload_pressed: Option<(Instant, u64)>,
    /// The bubbles of the extensions that are not pinned.
    extension_cluster: extensions::Cluster,
    /// Keeping this window in the session file.
    session: session::WindowSession,
    /// Pages asked whether they can be unloaded.
    idle: idle::IdleTabs,
    /// What went wrong last time, until it is dismissed.
    crash_notice: Option<crate::restore::Notice>,
    /// Whether to ask about usage counts, for someone who installed before
    /// the question was in onboarding, or left it unanswered there.
    usage_question: bool,
    /// The offer to move the app to Applications, where it can update.
    move_offer: Option<move_offer::MoveOffer>,
    /// Where the cards over the page were laid out.
    notices: notice::Notices,
    /// Pages that want to go somewhere, or take up more room.
    links: links::Links,
    /// The article reader mode is waiting for.
    reader: Option<pages::ReaderRequest>,
    /// The folder whose right-click menu is open, and where it was clicked.
    folder_menu: Option<(u64, gpui::Point<Pixels>)>,
    /// The folder being renamed, and its name so far.
    folder_edit: Option<(u64, LineEdit)>,
    folder_edit_focus: FocusHandle,
    /// The tab being renamed, and its name so far.
    tab_edit: Option<(u64, LineEdit)>,
    tab_edit_focus: FocusHandle,
    /// Tabs whose video Orbit floated when they were left, to put back when
    /// they show again.
    floated: HashSet<u64>,
    /// The tab waiting for its profile to load, to be shown once it has.
    waiting_for_profile: Option<u64>,
    /// A showing tab that lost its page to a change of profile, to load again.
    reload_in_profile: Option<u64>,
    /// Whether extensions reached each profile: `None` while finding out.
    profile_extensions: HashMap<String, Option<bool>>,
}

impl BrowserWindow {
    /// A window, with what `start` says it opens with.
    pub fn new(start: WindowStart, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::bare(cx);
        this.open(start, window, cx);
        this
    }

    /// A window that is on the screen before there is an engine to show a
    /// page with: the window and nothing in it. [`Self::open`] is the rest,
    /// once the engine has started. A start opens its windows this way, so
    /// that macOS is putting them up while the engine starts.
    pub fn waiting(cx: &mut Context<Self>) -> Self {
        let mut this = Self::bare(cx);
        this.opening = true;
        this
    }

    /// Whether this is still a window with nothing in it.
    pub fn is_opening(&self) -> bool {
        self.opening
    }

    /// The window's own state, before it has anything to show.
    fn bare(cx: &mut Context<Self>) -> Self {
        Self {
            opening: false,
            onboarding: false,
            spaces: Vec::new(),
            current: 0,
            tab_menu: None,
            hovered_tab: None,
            active: None,
            recent: Vec::new(),
            closed: Vec::new(),
            undo_closed: Vec::new(),
            next_id: 0,
            command_bar: None,
            leaving_command_bar: None,
            address_hidden: false,
            find: None,
            find_focus: cx.focus_handle(),
            root_focus: cx.focus_handle(),
            space_menu: None,
            space_tip: None,
            space_tip_wait: None,
            space_switch: None,
            swipe: None,
            swipe_release: None,
            show_sidebar: true,
            peeking: false,
            peek_task: None,
            sidebar_width: crate::prefs::sidebar_width()
                .unwrap_or(SIDEBAR_WIDTH)
                .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH),
            visible_sidebar_width: SIDEBAR_WIDTH,
            sidebar_drag: None,
            dragging_tab: None,
            traffic_lights_hidden: false,
            traffic_lights_at: (0., 1.),
            sidebar_inset: 0.,
            sidebar_slide: None,
            dock_slide: None,
            held_page: None,
            toast: None,
            toast_generation: 0,
            calls: Default::default(),
            asking: Default::default(),
            sharing: Default::default(),
            store_pages: Default::default(),
            page_ui: Default::default(),
            extensions_open: false,
            extensions_closed: None,
            reload_pressed: None,
            space_dialog: None,
            extension_cluster: Default::default(),
            session: Default::default(),
            idle: Default::default(),
            crash_notice: None,
            usage_question: false,
            move_offer: None,
            notices: notice::Notices::default(),
            links: Default::default(),
            reader: None,
            folder_menu: None,
            folder_edit: None,
            folder_edit_focus: cx.focus_handle(),
            tab_edit: None,
            tab_edit_focus: cx.focus_handle(),
            floated: HashSet::new(),
            waiting_for_profile: None,
            reload_in_profile: None,
            profile_extensions: HashMap::new(),
        }
    }

    /// Fills the window in: its spaces, what `start` opens it with, and
    /// everything that watches it from then on. Once, for a window made by
    /// [`Self::waiting`]; [`Self::new`] does it itself.
    pub fn open(&mut self, start: WindowStart, window: &mut Window, cx: &mut Context<Self>) {
        let this = self;
        this.opening = false;
        // Light or dark, as the system is, and again whenever it changes.
        crate::style::set_appearance(window.appearance());
        cx.observe_window_appearance(window, |_, window, cx| {
            if crate::style::set_appearance(window.appearance()) {
                cx.refresh_windows();
            }
            cx.notify();
        })
        .detach();
        // Spaces and their pins, not loaded until opened, then whatever the
        // window was opened for.
        this.load_spaces(cx);
        this.begin(start, window, cx);
        this.watch_tab_rename(window, cx);
        // The History menu lists what the window in front closed. Looked at
        // after this update, when the window can be read again.
        cx.observe_self(|_, cx| cx.defer(pages::sync_history_menu))
            .detach();
        cx.observe_window_activation(window, |_, _, cx| cx.defer(pages::sync_history_menu))
            .detach();
        // An agent's window keeps to its own space and is not kept for the
        // next launch. It goes without extensions for now.
        if !this.is_private() && !this.is_agent() {
            this.watch_session(window, cx);
            Self::watch_shared_spaces(window, cx);
            Self::attach_extensions(window, cx);
        }
        if this.is_agent() {
            Self::watch_agent_place(window, cx);
        }
        Self::watch_idle_tabs(cx);
        Self::watch_downloads(window, cx);
        // Dev tool: ORBIT_DEV_RESIZE_SWEEP=1 grows and shrinks the window for a
        // few seconds, through the same resize path a drag takes, so resize
        // smoothness can be checked (with RUST_LOG=perf=debug) without a mouse.
        // Dev tool: ORBIT_DEV_COMMAND_BAR=<text> opens the command bar with that
        // text typed, to check its look and suggestions without a keyboard.
        if let Ok(text) = crate::dev::var("ORBIT_DEV_COMMAND_BAR") {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update_in(cx, |this, window, cx| {
                    // ORBIT_DEV_COMMAND_BAR_IN_PLACE=1 opens it as Cmd-L does.
                    let new_tab = crate::dev::var("ORBIT_DEV_COMMAND_BAR_IN_PLACE").is_err();
                    this.open_command_bar(new_tab, window, cx);
                    if let Some((handle, _)) = &this.command_bar {
                        handle
                            .update(cx, |bar, _, cx| bar.type_text(&text, cx))
                            .ok();
                    }
                })
                .ok();
                // ORBIT_DEV_COMMAND_BAR_DISMISS=<seconds> closes it again
                // after that long, as Escape does.
                let Some(wait) = crate::dev::var("ORBIT_DEV_COMMAND_BAR_DISMISS")
                    .ok()
                    .and_then(|wait| wait.parse::<f32>().ok())
                else {
                    return;
                };
                cx.background_executor()
                    .timer(Duration::from_secs_f32(wait))
                    .await;
                this.update_in(cx, |this, _, cx| {
                    if let Some((handle, _)) = &this.command_bar {
                        handle.update(cx, |bar, _, cx| bar.dismiss_now(cx)).ok();
                    }
                })
                .ok();
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_CLOSE_TAB=1 opens a second tab and closes it again,
        // to check that closing a tab leaves the window open.
        if crate::dev::var("ORBIT_DEV_CLOSE_TAB").is_ok() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update_in(cx, |this, window, cx| {
                    this.open_tab("https://example.com/".into(), window, cx)
                })
                .ok();
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update_in(cx, |this, window, cx| {
                    if let Some(id) = this.active {
                        this.close_tab(id, window, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
        Self::dev_call(window, cx);
        // Dev tool: ORBIT_DEV_SETTINGS=<tab> opens the settings window a
        // while after the window is up, on that tab ("1" for the first):
        // late enough for ORBIT_DEV_NEW_SPACE=create to have made its space,
        // so they can be seen in a color.
        if crate::dev::var("ORBIT_DEV_SETTINGS").is_ok() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(9)).await;
                this.update_in(cx, |this, window, cx| this.open_settings(window, cx))
                    .ok();
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_OPEN=<address> opens a tab on it a little after
        // the window is up, and ORBIT_DEV_OPEN_THEN=<address> sends that tab
        // on to another a while later: for a look at a page with no pointer,
        // and at a tab going from one engine to the other.
        if let Ok(url) = crate::dev::var("ORBIT_DEV_OPEN") {
            let then = crate::dev::var("ORBIT_DEV_OPEN_THEN").ok();
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update_in(cx, |this, window, cx| this.open_tab(url, window, cx))
                    .ok();
                cx.background_executor().timer(Duration::from_secs(7)).await;
                this.update_in(cx, |this, window, cx| {
                    if let Some(page) = this.active_webview() {
                        // ORBIT_DEV_EVAL=<script> runs in the page first: a
                        // script that sets document.title says what it found
                        // where a window's title can be read.
                        if let Ok(script) = crate::dev::var("ORBIT_DEV_EVAL") {
                            page.read(cx).eval(&script);
                        }
                        if let Some(then) = &then {
                            page.read(cx).load_url(then);
                        }
                    }
                    // ORBIT_DEV_SPLIT_DROP=left or =right lights that side
                    // of the page up as a dragged tab would.
                    if let Ok(side) = crate::dev::var("ORBIT_DEV_SPLIT_DROP") {
                        this.dev_split_drop(&side, cx);
                    }
                    // ORBIT_DEV_SPLIT_TOGGLE splits the tab just opened with
                    // the one before it, or ends its split: for a look at
                    // the slide.
                    if crate::dev::var("ORBIT_DEV_SPLIT_TOGGLE").is_ok() {
                        this.toggle_split(window, cx);
                    }
                    // ORBIT_DEV_TEAR_OFF takes the tab just opened out of
                    // the window, as letting go of it outside would.
                    if let (Ok(_), Some(id)) = (crate::dev::var("ORBIT_DEV_TEAR_OFF"), this.active)
                    {
                        let at = gpui::point(px(360.), px(140.));
                        this.tear_off(id, at, window, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
        // Dev tools: ORBIT_DEV_NEW_SPACE=1 opens with the dialog for a new
        // space out, to look at, and ORBIT_DEV_SPACE_EDITOR=1 with the one
        // for the current space. Neither takes the keyboard.
        // With `create` for a value, either is filled in and answered; with
        // `icons`, `colors` or `emoji`, that part is out.
        let new_space = crate::dev::var("ORBIT_DEV_NEW_SPACE").ok();
        let edit_space = crate::dev::var("ORBIT_DEV_SPACE_EDITOR").ok();
        if new_space.is_some() || edit_space.is_some() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update_in(cx, |this, window, cx| {
                    this.open_space_dialog(new_space.is_none(), false, window, cx);
                    match new_space.or(edit_space).as_deref() {
                        Some("create") => this.dev_answer_space_dialog(cx),
                        Some("icons") => this.dev_open_space_popover(None, cx),
                        Some("colors") => {
                            this.dev_open_space_popover(Some(space_dialog::Back::Colors), cx)
                        }
                        Some("emoji") => {
                            this.dev_open_space_popover(Some(space_dialog::Back::Emoji), cx)
                        }
                        _ => {}
                    }
                })
                .ok();
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_SPACE_MENU=1 opens with the current space's
        // right-click menu out.
        if crate::dev::var("ORBIT_DEV_SPACE_MENU").is_ok() {
            this.space_menu = Some(this.current);
        }
        // Dev tool: ORBIT_DEV_TAB_MENU=<x,y> opens with the first pin's (or else
        // first favorite's) right-click menu out at that point.
        if let Ok(at) = crate::dev::var("ORBIT_DEV_TAB_MENU") {
            let at: Vec<f32> = at.split(',').filter_map(|n| n.parse().ok()).collect();
            let id = this.space().favorites.first().map(|tab| tab.id);
            let id = this
                .tabs()
                .first()
                .filter(|tab| tab.pinned)
                .map(|tab| tab.id)
                .or(id);
            if let (Some(id), [x, y]) = (id, at.as_slice()) {
                this.tab_menu = Some((id, point(px(*x), px(*y))));
            }
        }
        // Dev tool: ORBIT_DEV_INSTALL_PROMPT=1 shows the store's install prompt
        // after 9 seconds, once the other dev tools have had their turn, for
        // a made-up extension.
        if crate::dev::var("ORBIT_DEV_INSTALL_PROMPT").is_ok() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(9)).await;
                this.update_in(cx, |this, window, cx| this.dev_install_prompt(window, cx))
                    .ok();
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_MINIMIZE=1 minimizes the window after 3 seconds.
        if crate::dev::var("ORBIT_DEV_MINIMIZE").is_ok() {
            cx.spawn_in(window, async move |_, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                cx.update(|window, _| window.minimize_window()).ok();
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_TOGGLE_SIDEBAR=1 hides the sidebar after 3 seconds.
        if crate::dev::var("ORBIT_DEV_TOGGLE_SIDEBAR").is_ok() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                this.update(cx, |this, cx| this.toggle_sidebar(cx)).ok();
                // ORBIT_DEV_PEEK=1 then peeks it out as if the pointer rested on
                // the left edge.
                if crate::dev::var("ORBIT_DEV_PEEK").is_ok() {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    this.update(cx, |this, cx| this.set_peeking(true, cx)).ok();
                    // ORBIT_DEV_PEEK_SPACE=1 then goes to the next space, as a
                    // click on its icon in the peeking sidebar does.
                    if crate::dev::var("ORBIT_DEV_PEEK_SPACE").is_ok() {
                        cx.background_executor().timer(Duration::from_secs(3)).await;
                        this.update_in(cx, |this, window, cx| {
                            let next = (this.current + 1) % this.spaces.len();
                            this.enter_space(next, None, window, cx)
                        })
                        .ok();
                    }
                }
            })
            .detach();
        }
        // Dev tool: ORBIT_DEV_SPACE_TIP=<index> shows that space's name above
        // its icon, as resting the pointer there does.
        if let Some(index) = crate::dev::var("ORBIT_DEV_SPACE_TIP")
            .ok()
            .and_then(|index| index.parse().ok())
        {
            this.space_tip = Some(index);
        }
        // Dev tool: ORBIT_DEV_SWIPE=1 swipes to the next space and back a few
        // times, the way two fingers on the sidebar do, so the switch can be
        // timed (with RUST_LOG=perf=debug) without a trackpad.
        if crate::dev::var("ORBIT_DEV_SWIPE").is_ok() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(8)).await;
                for round in 0..6u32 {
                    let direction = if round % 2 == 0 { -1. } else { 1. };
                    for step in 1..=30u32 {
                        this.update(cx, |this, cx| {
                            this.swipe = Some(Swipe::Sideways(direction * 4. * step as f32));
                            cx.notify();
                        })
                        .ok();
                        cx.background_executor()
                            .timer(Duration::from_millis(8))
                            .await;
                    }
                    this.update_in(cx, |this, window, cx| {
                        if let Some(Swipe::Sideways(offset)) = this.swipe.take() {
                            this.finish_swipe(this.rubber_band(offset), window, cx);
                        }
                    })
                    .ok();
                    cx.background_executor()
                        .timer(Duration::from_millis(1500))
                        .await;
                }
            })
            .detach();
        }
        if crate::dev::var("ORBIT_DEV_RESIZE_SWEEP").is_ok() {
            cx.spawn_in(window, async move |_, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                for step in 0..90u32 {
                    let t = (step as f32 / 90. * std::f32::consts::TAU).sin();
                    let size = gpui::size(px(1280. + 300. * t), px(860. + 120. * t));
                    cx.update(|window, _| window.resize(size)).ok();
                    cx.background_executor()
                        .timer(Duration::from_millis(33))
                        .await;
                }
            })
            .detach();
        }
        cx.notify();
    }

    // The sidebar

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.has_no_sidebar() {
            return;
        }
        // Toggling while peeking keeps the sidebar out for good.
        // The page then makes room for it, from under the floating sidebar.
        let shown = self.sidebar_visible();
        let (from, _) = self.sidebar_progress();
        let (dock_from, _) = self.dock_progress();
        self.peeking = false;
        self.peek_task = None;
        self.show_sidebar = !shown;
        self.dock_slide = Some(SidebarSlide {
            start: Instant::now(),
            from: dock_from,
        });
        self.start_sidebar_slide(from, cx);
    }

    /// Whether the sidebar is out: kept open, or peeking.
    fn sidebar_visible(&self) -> bool {
        self.show_sidebar || self.peeking
    }

    /// A window that has no sidebar at all, shown or to bring out: a first
    /// run, and an agent's window.
    fn has_no_sidebar(&self) -> bool {
        self.onboarding || self.is_agent()
    }

    /// Floats the hidden sidebar out over the page, or puts it back, with
    /// the same slide as Cmd-S. The page stays where it is.
    fn set_peeking(&mut self, peeking: bool, cx: &mut Context<Self>) {
        log::debug!(target: "input", "peek {peeking}: was {}, kept {}", self.peeking, self.show_sidebar);
        if self.peeking != peeking && !self.show_sidebar {
            let (from, _) = self.sidebar_progress();
            self.peeking = peeking;
            self.start_sidebar_slide(from, cx);
        }
    }

    /// Slides from `from`, where the sidebar was before its state changed,
    /// to wherever the new state puts it.
    fn start_sidebar_slide(&mut self, from: f32, cx: &mut Context<Self>) {
        self.sidebar_slide = Some(SidebarSlide {
            start: Instant::now(),
            from,
        });
        cx.notify();
    }

    /// With the sidebar hidden, resting the pointer on the window's left
    /// edge brings it out, and moving away puts it back, as in Arc. Both wait
    /// a moment, so brushing past the edge does nothing and the sidebar does
    /// not flicker.
    fn peek_on_mouse_move(&mut self, x: f32, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_no_sidebar() {
            return;
        }
        if self.show_sidebar
            || self.sidebar_drag.is_some()
            || self.dragging_tab.is_some()
            || self.is_page_fullscreen()
        {
            return;
        }
        let peeking = self.peeking;
        let wanted = if peeking {
            // Keep it out while the pointer is over it, or close to it.
            x <= self.visible_sidebar_width + 24.
        } else {
            x <= PEEK_EDGE
        };
        if wanted == peeking {
            // Already where the pointer wants it: drop any pending change.
            self.peek_task = None;
            return;
        }
        if self.peek_task.is_some() {
            return;
        }
        let delay = if wanted {
            PEEK_OPEN_DELAY
        } else {
            PEEK_CLOSE_DELAY
        };
        self.peek_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                this.peek_task = None;
                this.set_peeking(wanted, cx);
            })
            .ok();
        }));
    }

    /// Cmd-M. The command bar is a window of its own, which macOS would leave
    /// on screen, so it closes first.
    fn minimize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_overlays = self.command_bar.is_some() || self.leaving_command_bar.is_some();
        self.close_command_bar(cx);
        if !had_overlays {
            window.minimize_window();
            return;
        }
        cx.spawn_in(window, async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(30))
                .await;
            cx.update(|window, _| window.minimize_window()).ok();
        })
        .detach();
    }

    /// How far the sidebar is out, from 0 (hidden) to 1 (shown), and whether
    /// it is still moving.
    fn sidebar_progress(&self) -> (f32, bool) {
        if self.is_page_fullscreen() || self.has_no_sidebar() {
            return (0., false);
        }
        // Peeking in or out, with the page staying put: no Cmd-S slide of
        // the page is under way.
        let floating = !self.show_sidebar && self.dock_slide.is_none();
        let (duration, ease): (Duration, fn(f32) -> f32) = if !floating {
            (SIDEBAR_SLIDE, ease_out_cubic)
        } else if self.peeking {
            (PEEK_SLIDE_IN, ease_peek_in)
        } else {
            (PEEK_SLIDE_OUT, ease_peek_out)
        };
        Self::slide_progress(
            self.sidebar_slide.as_ref(),
            self.sidebar_visible(),
            duration,
            ease,
        )
    }

    /// How much room the page makes for the sidebar, from 0 (none: it fills
    /// the window, and a peeking sidebar floats over it) to 1 (kept open
    /// beside it), and whether that is still changing.
    fn dock_progress(&self) -> (f32, bool) {
        if self.is_page_fullscreen() || self.has_no_sidebar() {
            return (0., false);
        }
        Self::slide_progress(
            self.dock_slide.as_ref(),
            self.show_sidebar,
            SIDEBAR_SLIDE,
            ease_out_cubic,
        )
    }

    fn slide_progress(
        slide: Option<&SidebarSlide>,
        shown: bool,
        duration: Duration,
        ease: fn(f32) -> f32,
    ) -> (f32, bool) {
        let target = if shown { 1. } else { 0. };
        let Some(slide) = slide else {
            return (target, false);
        };
        // Dev tool: ORBIT_DEV_SLOW_SLIDE=1 slows the slide tenfold, to watch it.
        let duration = duration.as_secs_f32()
            * if crate::dev::var_os("ORBIT_DEV_SLOW_SLIDE").is_some() {
                10.
            } else {
                1.
            };
        let elapsed = slide.start.elapsed().as_secs_f32() / duration;
        if elapsed >= 1. {
            return (target, false);
        }
        let eased = ease(elapsed);
        (slide.from + (target - slide.from) * eased, true)
    }

    // Tabs

    /// Adds an unloaded tab in its sidebar position and returns its id.
    fn add_tab(&mut self, url: String, title: String, icon: &'static str, pinned: bool) -> u64 {
        self.add_tab_in(self.current, url, title, icon, pinned)
    }

    /// The same, in any space: `space` is an index into `spaces`.
    fn add_tab_in(
        &mut self,
        space: usize,
        url: String,
        title: String,
        icon: &'static str,
        pinned: bool,
    ) -> u64 {
        let id = self.next_tab_id();
        let space = &mut self.spaces[space];
        let tab = Tab {
            icon,
            profile: profiles::for_page(&url, space.profile.as_deref()),
            ..Tab::unloaded(id, url, title, pinned)
        };
        // Pinned tabs go at the end of the pinned group, new unpinned tabs at
        // the top of the Today group. Both land at the boundary.
        let boundary = space.pinned_count();
        space.tabs.insert(boundary, tab);
        id
    }

    fn next_tab_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    fn space(&self) -> &Space {
        &self.spaces[self.current]
    }

    /// The current space's tabs.
    fn tabs(&self) -> &[Tab] {
        &self.spaces[self.current].tabs
    }

    fn tabs_mut(&mut self) -> &mut Vec<Tab> {
        &mut self.spaces[self.current].tabs
    }

    fn pinned_count(&self) -> usize {
        self.space().pinned_count()
    }

    /// Where a tab is in the current space.
    fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs().iter().position(|tab| tab.id == id)
    }

    /// What the History menu calls the tabs closed last, most recent first.
    /// A private window says nothing: the menu bar outlives it.
    pub(super) fn recently_closed(&self) -> Vec<String> {
        if self.is_private() || self.is_agent() {
            return Vec::new();
        }
        let closed = self
            .closed
            .iter()
            .rev()
            .take(crate::actions::RECENTLY_CLOSED);
        closed
            .map(|(url, title)| {
                let name = if title.trim().is_empty() { url } else { title };
                // A menu as wide as a long title pushes off the screen.
                let mut short: String = name.chars().take(60).collect();
                if name.chars().count() > 60 {
                    short.push('…');
                }
                short
            })
            .collect()
    }

    /// Brings back a closed tab, counted from the one closed last.
    fn reopen_closed(&mut self, back: usize, window: &mut Window, cx: &mut Context<Self>) {
        // An agent's tabs are its own: the person closes them, but brings
        // none back, into whichever space the window is showing.
        if self.is_agent() {
            return;
        }
        let Some(at) = self.closed.len().checked_sub(back + 1) else {
            return;
        };
        let (url, _) = self.closed.remove(at);
        self.open_tab(url, window, cx);
        cx.notify();
    }

    /// The space a favorite in `profile` goes to when it comes from somewhere
    /// that has no spaces of its own: the first in that profile, or else the
    /// one showing.
    fn favorite_home(&self, profile: Option<&str>) -> usize {
        let profile = profile.unwrap_or_default();
        self.spaces
            .iter()
            .position(|space| space.profile.as_deref().unwrap_or_default() == profile)
            .unwrap_or(self.current)
    }

    /// Where a tab is in the current space's favorites.
    fn favorite_index(&self, id: u64) -> Option<usize> {
        self.space().favorites.iter().position(|tab| tab.id == id)
    }

    /// Which space has a tab as a favorite, and where in its favorites.
    fn find_favorite(&self, id: u64) -> Option<(usize, usize)> {
        self.spaces.iter().enumerate().find_map(|(space, s)| {
            s.favorites
                .iter()
                .position(|tab| tab.id == id)
                .map(|index| (space, index))
        })
    }

    /// Every tab there is, each space's favorites first.
    fn all_tabs(&self) -> impl Iterator<Item = &Tab> {
        self.spaces
            .iter()
            .flat_map(|space| space.favorites.iter().chain(&space.tabs))
    }

    /// The tabs that can show without changing space.
    fn tabs_in_view(&self) -> impl Iterator<Item = &Tab> {
        self.space().favorites.iter().chain(self.tabs())
    }

    fn in_view(&self, id: u64) -> bool {
        self.tabs_in_view().any(|tab| tab.id == id)
    }

    /// Which space a tab is in, and where in its tabs. Favorites are not
    /// among them: see `find_favorite`.
    fn find_tab(&self, id: u64) -> Option<(usize, usize)> {
        self.spaces.iter().enumerate().find_map(|(space, s)| {
            s.tabs
                .iter()
                .position(|tab| tab.id == id)
                .map(|index| (space, index))
        })
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.spaces
            .iter_mut()
            .flat_map(|space| space.favorites.iter_mut().chain(&mut space.tabs))
            .find(|tab| tab.id == id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.active
            .and_then(|id| self.tabs_in_view().find(|tab| tab.id == id))
    }

    fn active_webview(&self) -> Option<Entity<Webview>> {
        self.active_tab().and_then(|tab| tab.webview.clone())
    }

    /// How a page of Orbit's is set up, whatever window it ends up in.
    fn page_options(url: &str) -> WebviewOptions {
        WebviewOptions {
            // The page is Chromium's own native view, as in Chrome: scrolling,
            // resizing and input are native. ORBIT_OSR=1 renders off-screen and
            // draws the page with gpui instead.
            windowed: crate::dev::var("ORBIT_OSR").is_err(),
            reserved_shortcuts: crate::actions::browser_shortcuts(),
            // Off-screen only. Zero-copy: CEF renders into an IOSurface that
            // gpui draws directly (our vendored gpui handles BGRA surfaces).
            // ORBIT_CPU_FRAMES=1 copies every frame through the CPU instead.
            accelerated: crate::dev::var("ORBIT_CPU_FRAMES").is_err(),
            // The page is the card: same 12px rounding, no border around it,
            // so no sliver of anything shows at its corners.
            corner_radius: PAGE_RADIUS,
            context_menu: Some(page_ui::context_menu),
            answers_requests: true,
            ..WebviewOptions::url(url)
        }
    }

    fn build_webview(
        &self,
        tab_id: u64,
        url: &str,
        profile: Option<&str>,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Webview> {
        let options = WebviewOptions {
            hidden,
            // An agent's page is drawn by gpui, not in a view of Chromium's
            // own: it goes on drawing while the window is behind others, at
            // a size that stays put, so what the agent reads does not depend
            // on what is in front.
            windowed: Self::page_options(url).windowed && !self.is_agent(),
            engine: self.engine_at(url),
            ephemeral: self.is_private(),
            ephemeral_store: self.links.private.clone(),
            profile: profile.and_then(profiles::folder),
            context_menu: Some(if self.is_private() {
                page_ui::private_context_menu
            } else {
                page_ui::context_menu
            }),
            ..Self::page_options(url)
        };
        let webview = cx.new(|cx| Webview::new(window, cx, options));
        Self::watch_webview(tab_id, &webview, window, cx);
        webview
    }

    /// Hooks a tab up to its page, new or adopted.
    fn watch_webview(
        tab_id: u64,
        webview: &Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Repaint the chrome when the title, URL, load state, or icon changes,
        // and remember the icon on the tab.
        cx.observe(webview, move |this, webview, cx| {
            if let Some(icon) = webview.read(cx).favicon() {
                if let Some(tab) = this.tab_mut(tab_id) {
                    let changed = tab
                        .favicon
                        .as_ref()
                        .is_none_or(|old| !Arc::ptr_eq(old, &icon));
                    tab.favicon = Some(icon);
                    // A pinned site's icon is kept for the next launch.
                    if changed && tab.pinned {
                        this.save_spaces(cx);
                    }
                }
            }
            cx.notify()
        })
        .detach();
        // A streaming site's page is WebKit's, and any other Chromium's: the
        // tab changes engine as it goes from one to the other.
        cx.observe_in(webview, window, move |this, webview, window, cx| {
            this.follow_engine(tab_id, &webview, window, cx)
        })
        .detach();
        Self::watch_calls(tab_id, webview, cx);
        Self::watch_page(tab_id, webview, window, cx);
        Self::watch_sharing(tab_id, webview, window, cx);
        Self::watch_split_focus(tab_id, webview, window, cx);
    }

    /// Shows a tab, loading it first if it has never been opened. A tab in
    /// another space switches to that space.
    fn activate(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.favorite_index(id).is_none() {
            let found = self.find_tab(id).or_else(|| self.find_favorite(id));
            let Some((space, _)) = found else {
                return;
            };
            if space != self.current {
                self.enter_space(space, Some(id), window, cx);
                return;
            }
        }
        if !self.profile_ready_for(id, window, cx) {
            return;
        }
        // Whatever was asked for last is what shows.
        self.waiting_for_profile = None;
        if self.active != Some(id) {
            self.close_find(window, cx);
            self.close_space_editor(window, cx);
            // Later: the hubs reach back into this window.
            cx.defer(extensions::close_popups);
            if !self.links.splits.together(self.active, id) {
                self.float_videos_showing(cx);
                if let Some(previous) = self.active_webview() {
                    previous.read(cx).set_hidden(true);
                }
            }
        }

        let Some(webview) = self.load_tab(id, false, window, cx) else {
            return;
        };
        // A dead page stays hidden behind the recovery card.
        let crashed = self.tab_mut(id).is_some_and(|tab| {
            tab.last_used = crate::session::unix_now();
            tab.crashed.is_some()
        });
        webview.read(cx).set_hidden(crashed);
        self.active = Some(id);
        // A tab has been chosen in this run: the one that came back asleep
        // is no longer what to show next time.
        self.session.a_tab_was_shown();
        self.land_videos_showing(cx);
        self.page_ui.audio.tab_shown(id);
        self.recent.retain(|recent| *recent != id);
        self.recent.insert(0, id);
        if self.command_bar.is_none() {
            window.focus(&webview.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// A tab's page, loaded if it has never been opened.
    fn load_tab(
        &mut self,
        id: u64,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Webview>> {
        let tab = self.tab_mut(id)?;
        if let Some(webview) = &tab.webview {
            return Some(webview.clone());
        }
        // A tab put to sleep picks up where it was.
        let url = tab.resume_url.take().unwrap_or_else(|| tab.url.clone());
        let profile = tab.profile.clone();
        let webview = self.build_webview(id, &url, profile.as_deref(), hidden, window, cx);
        self.tab_mut(id)?.webview = Some(webview.clone());
        Some(webview)
    }

    fn open_tab(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.add_tab(url, String::new(), "world", false);
        self.activate(id, window, cx);
    }

    /// Opens what a tab shows in a new Today tab right after it, or at the
    /// top of Today for a pinned tab or favorite, and switches to it. Its
    /// back and forward history stays behind.
    fn duplicate_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.all_tabs().find(|tab| tab.id == id) else {
            return;
        };
        let (url, title, icon) = (tab.url(cx), tab.title(cx), tab.icon);
        let (favicon, profile) = (tab.favicon.clone(), tab.profile.clone());
        let space = self.find_tab(id).map_or(self.current, |(space, _)| space);
        let new_id = self.next_tab_id();
        let copy = Tab {
            icon,
            favicon,
            profile,
            ..Tab::unloaded(new_id, url, title, false)
        };
        let tabs = &mut self.spaces[space].tabs;
        let at = tabs
            .iter()
            .position(|tab| tab.id == id && !tab.pinned)
            .map_or_else(
                || tabs.iter().take_while(|tab| tab.pinned).count(),
                |index| index + 1,
            );
        tabs.insert(at, copy);
        self.activate(new_id, window, cx);
    }

    /// Cmd-W. An unpinned tab goes away (Cmd-Shift-T brings it back); a pinned
    /// tab or favorite stays in the sidebar but unloads and returns to its
    /// pinned URL.
    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.ask_page_to_close(id, window, cx) {
            return;
        }
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        if !tab.pinned {
            self.remove_tab(id, window, cx);
            return;
        }
        if let Some(webview) = tab.webview.take() {
            webview.read(cx).set_hidden(true);
        }
        tab.resume_url = None;
        tab.crashed = None;
        // Its other half would load it right back.
        self.links.splits.leave(id);
        self.leave_tab(id, window, cx);
    }

    /// Takes a tab out of the sidebar for good, pinned or not. Cmd-Shift-T
    /// brings it back, as a Today tab.
    fn remove_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let (tab, space, favorite, index) = if let Some((space, index)) = self.find_favorite(id) {
            (
                self.spaces[space].favorites.remove(index),
                space,
                true,
                index,
            )
        } else if let Some((space, index)) = self.find_tab(id) {
            (self.spaces[space].tabs.remove(index), space, false, index)
        } else {
            return;
        };
        if let Some(webview) = &tab.webview {
            webview.read(cx).set_hidden(true);
        }
        if self.is_agent() {
            self.agent_tab_gone(&tab, cx);
        }
        self.closed.push((tab.url(cx), tab.title(cx)));
        self.leave_tab(id, window, cx);
        let pinned = tab.pinned;
        let closed = ClosedTab {
            tab: tab.without_its_page(cx),
            space: self.spaces[space].id,
            favorite,
            index,
        };
        self.remember_closed(vec![closed], cx);
        if pinned {
            self.save_spaces(cx);
            self.show_toast("Removed. ⌘Z brings it back.", cx);
        }
    }

    /// Keeps what one act closed, for Cmd-Z, and takes Cmd-Z from the pages
    /// for it: until the user types into one, where it is theirs to undo
    /// what they wrote.
    fn remember_closed(&mut self, closed: Vec<ClosedTab>, cx: &mut Context<Self>) {
        // An agent's window brings nothing back, so it keeps Cmd-Z from no
        // page.
        if closed.is_empty() || self.is_agent() {
            return;
        }
        self.undo_closed.push(closed);
        let over = self.undo_closed.len().saturating_sub(UNDO_CLOSED_KEPT);
        self.undo_closed.drain(..over);
        self.hold_undo_key(cx);
    }

    /// Takes Cmd-Z from the pages while there is a close to undo, and gives
    /// it back when there is none.
    fn hold_undo_key(&self, cx: &mut Context<Self>) {
        let keys: &[String] = if self.undo_closed.is_empty() {
            &[]
        } else {
            &["cmd-z".to_string()]
        };
        if let Some(engine) = cx.try_global::<crate::Engine>() {
            engine.0.reserve_until_typing(keys);
        }
    }

    /// Cmd-Z. In one of the browser's own fields, and in a page that has
    /// been typed in since the last close, it undoes what was written.
    /// Otherwise it undoes the last close, as Arc does.
    fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let in_a_field = self.find_focus.is_focused(window)
            || self.folder_edit_focus.is_focused(window)
            || self.tab_edit_focus.is_focused(window);
        if !in_a_field && !self.undo_closed.is_empty() {
            let still_held = cx
                .try_global::<crate::Engine>()
                .is_some_and(|engine| engine.0.reserved_until_typing());
            if still_held {
                self.undo_close(window, cx);
                return;
            }
            // Typed in a page since: those closes are behind the user now.
            self.undo_closed.clear();
        }
        self.edit(EditCommand::Undo, window, cx);
    }

    /// Puts back what the last close took out, where it was. One tab comes
    /// back showing; the tabs of a Clear come back behind the one showing.
    fn undo_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // As `reopen_closed`: not in an agent's window.
        if self.is_agent() {
            return;
        }
        let Some(batch) = self.undo_closed.pop() else {
            return;
        };
        let alone = batch.len() == 1;
        let mut back = None;
        let mut saved = false;
        for closed in batch {
            // Its space may have been deleted since.
            let Some(space) = self
                .spaces
                .iter()
                .position(|space| space.id == closed.space)
            else {
                continue;
            };
            let id = self.next_tab_id();
            let mut tab = Tab { id, ..closed.tab };
            let url = tab.resume_url.clone().unwrap_or_else(|| tab.url.clone());
            let space = &mut self.spaces[space];
            if tab
                .folder
                .is_some_and(|folder| !space.folders.iter().any(|f| f.id == folder))
            {
                tab.folder = None;
            }
            saved |= tab.pinned || closed.favorite;
            if closed.favorite {
                let at = closed.index.min(space.favorites.len());
                space.favorites.insert(at, tab);
            } else {
                // Pins stay above Today, whatever has moved since.
                let pins = space.tabs.iter().take_while(|tab| tab.pinned).count();
                let at = if tab.pinned {
                    closed.index.min(pins)
                } else {
                    closed.index.clamp(pins, space.tabs.len())
                };
                space.tabs.insert(at, tab);
            }
            // Back in the sidebar, so not also in the list of closed tabs.
            if let Some(at) = self.closed.iter().rposition(|(closed, _)| *closed == url) {
                self.closed.remove(at);
            }
            back = Some(id);
        }
        self.hold_undo_key(cx);
        if saved {
            self.save_spaces(cx);
        }
        if let (true, Some(id)) = (alone, back) {
            self.activate(id, window, cx);
        }
        cx.notify();
    }

    /// Moves on from a tab that was just unloaded or removed.
    fn leave_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.recent.retain(|recent| *recent != id);
        // Its page, and any video floating from it, went with it.
        self.floated.remove(&id);
        if self.active == Some(id) {
            self.active = None;
            self.close_find(window, cx);
            // An agent's window shows the agent's tab next, which it follows
            // again, in whatever space that is.
            match self.agent_shows_next().filter(|_| self.is_agent()) {
                Some(next) => self.activate(next, window, cx),
                None => self.activate_most_recent(window, cx),
            }
        }
        cx.notify();
    }

    /// After the active tab goes away, fall back to the last tab used in this
    /// space that is still loaded, or is a Today tab that only slept or was
    /// restored. With none left the window shows its empty state.
    fn activate_most_recent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.recent.iter().copied().find(|id| {
            self.tabs_in_view()
                .any(|tab| tab.id == *id && (tab.webview.is_some() || !tab.pinned))
        });
        match next {
            Some(id) => self.activate(id, window, cx),
            None => window.focus(&self.root_focus, cx),
        }
    }

    fn activate_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        // An agent's window: the person looks at a tab in its row.
        if self.is_agent() {
            self.agent_key_tab(index, false, window, cx);
            return;
        }
        if let Some(id) = self.sidebar_order().get(index).copied() {
            self.activate(id, window, cx);
        }
    }

    /// Cmd-Opt-Down and Cmd-Opt-Up: the next or previous tab in sidebar order.
    fn cycle_tabs(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_agent() {
            self.agent_cycle(step, window, cx);
            return;
        }
        let order = self.sidebar_order();
        if order.is_empty() {
            return;
        }
        let len = order.len() as isize;
        // With no tab active, start just outside the list so the first step
        // lands on the first tab going down, or the last going up.
        let shown = self.active.and_then(|id| {
            let partner = self.links.splits.partner(id);
            order
                .iter()
                .position(|tab| *tab == id || Some(*tab) == partner)
        });
        let current = match shown {
            Some(index) => index as isize,
            None if step > 0 => -1,
            None => 0,
        };
        let next = (current + step).rem_euclid(len) as usize;
        self.activate_index(next, window, cx);
    }

    /// Puts a tab of the current space, or one of its favorites, at `to` in
    /// its favorites.
    fn move_to_favorites(&mut self, id: u64, to: usize, cx: &mut Context<Self>) {
        let tab = if let Some(from) = self.favorite_index(id) {
            self.spaces[self.current].favorites.remove(from)
        } else if let Some(from) = self.index_of(id) {
            let mut tab = self.tabs_mut().remove(from);
            if !tab.pinned {
                // Closing a favorite takes it back to where it was added.
                tab.url = tab.url(cx);
                tab.title = tab.title(cx);
            }
            tab.pinned = true;
            tab.folder = None;
            tab
        } else {
            return;
        };
        let favorites = &mut self.spaces[self.current].favorites;
        favorites.insert(to.min(favorites.len()), tab);
        cx.notify();
    }

    /// Turns a favorite into a pin of the current space, at the end of its
    /// pins. Says whether `id` was a favorite.
    fn unfavorite(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let Some(index) = self.favorite_index(id) else {
            return false;
        };
        let mut tab = self.spaces[self.current].favorites.remove(index);
        let profile = self.space().profile.clone();
        if self.change_tab_profile(&mut tab, profile, cx) {
            self.show_toast("It reloads in this Space's profile.", cx);
        }
        let boundary = self.pinned_count();
        self.tabs_mut().insert(boundary, tab);
        cx.notify();
        true
    }

    /// Moves a tab to `slot`, pinning, unpinning or favoriting it to match
    /// where it lands. Pinned tabs always stay ahead of Today's.
    fn move_tab(&mut self, id: u64, slot: DropSlot, cx: &mut Context<Self>) {
        match slot {
            DropSlot::Favorite(target) if target == id => return,
            DropSlot::Favorite(target) => {
                if let Some(to) = self.favorite_index(target) {
                    self.move_to_favorites(id, to, cx);
                }
                return;
            }
            DropSlot::FavoritesEnd => {
                self.move_to_favorites(id, usize::MAX, cx);
                return;
            }
            DropSlot::Folder(folder) => {
                self.move_tab_into_folder(id, folder, cx);
                return;
            }
            _ => {}
        }
        self.unfavorite(id, cx);
        let Some(from) = self.index_of(id) else {
            return;
        };
        let was_pinned = self.tabs()[from].pinned;
        // Pinned tabs other than the one moving.
        let other_pinned = self.pinned_count() - was_pinned as usize;
        // Where the tab ends up, as an index into the list once it is moved.
        let (to, pinned) = match slot {
            DropSlot::Favorite(_) | DropSlot::FavoritesEnd | DropSlot::Folder(_) => return,
            DropSlot::Tab(target) if target == id => return,
            DropSlot::Tab(target) => match self.index_of(target) {
                // Taking the target's index lands before it when moving up and
                // after it when moving down: either way, in its place.
                Some(to) => (to, self.tabs()[to].pinned),
                None => return,
            },
            DropSlot::PinnedStart => (0, true),
            DropSlot::PinnedEnd => (other_pinned, true),
            DropSlot::TodayStart => (other_pinned, false),
            DropSlot::TodayEnd => (self.tabs().len() - 1, false),
        };
        let to = if pinned {
            to.min(other_pinned)
        } else {
            to.max(other_pinned)
        };
        // On another tab it joins that tab's folder; anywhere else, none.
        let folder = match slot {
            DropSlot::Tab(target) => self.folder_of(target),
            _ => None,
        };
        if to == from && pinned == was_pinned && folder == self.tabs()[from].folder {
            return;
        }
        let mut tab = self.tabs_mut().remove(from);
        if pinned && !was_pinned {
            // Closing a pinned tab takes it back to where it was pinned.
            tab.url = tab.url(cx);
            tab.title = tab.title(cx);
        }
        log::debug!(target: "tabs", "move tab {id} from {from} to {to}, pinned {was_pinned} -> {pinned}");
        tab.pinned = pinned;
        tab.folder = folder;
        let tabs = self.tabs_mut();
        tabs.insert(to.min(tabs.len()), tab);
        self.settle_pins();
        cx.notify();
    }

    /// While a tab is dragged over `slot`, move it there.
    fn drag_tab_over(&mut self, dragged: u64, slot: DropSlot, cx: &mut Context<Self>) {
        if self.dragging_tab != Some(dragged) {
            self.dragging_tab = Some(dragged);
            cx.notify();
        }
        self.move_tab(dragged, slot, cx);
    }

    fn end_tab_drag(&mut self, cx: &mut Context<Self>) {
        if self.dragging_tab.take().is_some() {
            // The drag may have pinned, unpinned, favorited, or reordered.
            self.save_spaces(cx);
            cx.notify();
        }
    }

    /// Keeps the spaces and their pinned tabs for the next launch, and tells
    /// the other windows. The other windows hear now; the file is written a
    /// moment later off the main thread, once for a burst of changes (see
    /// `prefs::queue_spaces`), and on the way out (`finish_session`).
    fn save_spaces(&self, cx: &mut Context<Self>) {
        if self.is_private() || self.is_agent() {
            return;
        }
        let spaces = self.saved_spaces(cx);
        if crate::prefs::queue_spaces(spaces.clone(), self.current) {
            let executor = cx.background_executor().clone();
            cx.background_executor()
                .spawn(async move {
                    executor.timer(session::SAVE_DELAY).await;
                    crate::prefs::flush_spaces();
                })
                .detach();
        }
        Self::publish_spaces(spaces, cx);
    }

    /// Saves the spaces now, for an import to know whether it can stay.
    fn write_spaces(&self, cx: &mut Context<Self>) -> Result<(), String> {
        let spaces = self.saved_spaces(cx);
        crate::prefs::set_spaces(&spaces, self.current)?;
        Self::publish_spaces(spaces, cx);
        Ok(())
    }

    fn saved_spaces(&self, app: &App) -> Vec<crate::prefs::SavedSpace> {
        let saved_pin = |tab: &Tab| crate::prefs::SavedPin {
            // A pinned tab's own URL is where it was pinned, which is where
            // it goes back to; not wherever it has browsed since.
            url: tab.url.clone(),
            title: tab.title(app),
            name: tab.name.clone(),
            favicon: tab.favicon.clone(),
            folder: tab.folder,
            profile: tab.profile.clone(),
        };
        self.spaces
            .iter()
            .map(|space| crate::prefs::SavedSpace {
                id: space.id,
                name: space.name.clone(),
                icon: space.icon.clone(),
                theme: space.theme.clone(),
                pins: space
                    .tabs
                    .iter()
                    .filter(|tab| tab.pinned)
                    .map(saved_pin)
                    .collect(),
                favorites: space.favorites.iter().map(saved_pin).collect(),
                folders: space.saved_folders(),
                pins_collapsed: space.pins_collapsed,
                profile: space.profile.clone(),
            })
            .collect()
    }

    /// A thin place to drop a tab on the edge between two rows, `top` from
    /// where it stands in the list. It has no height in the list, and takes
    /// back the gap a child of the list is given.
    fn edge_drop_zone(slot: DropSlot, top: f32, cx: &mut Context<Self>) -> Div {
        let zone = div().absolute().top(px(top)).left_0().w_full().h(px(10.));
        div()
            .relative()
            .flex_shrink_0()
            .h(px(0.))
            .mb(px(-2.))
            .child(Self::tab_drop_zone(zone, slot, cx))
    }

    /// Makes an element in the sidebar a place tabs can be dragged to.
    fn tab_drop_zone<E: InteractiveElement>(
        element: E,
        slot: DropSlot,
        cx: &mut Context<Self>,
    ) -> E {
        element
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                    let (at, row) = (event.event.position, event.bounds);
                    if !row.contains(&at) {
                        if let DropSlot::Tab(target) = slot {
                            this.drag_tab_off_row(target, cx);
                        }
                        return;
                    }
                    let dragged = event.drag(cx).id;
                    // A tab takes another's place once it is most of the
                    // way across its row. Resting on the middle of it, it
                    // is there to split with it.
                    if let DropSlot::Tab(target) = slot {
                        let down = (at.y - row.top()) / row.size.height;
                        let across = (at.x - row.left()) / row.size.width;
                        if !this.drag_tab_onto_row(dragged, target, down, across, cx) {
                            return;
                        }
                    }
                    this.drag_tab_over(dragged, slot, cx);
                }),
            )
            .on_drop(cx.listener(|this, _: &DraggedTab, window, cx| {
                this.drop_tab_on_row(window, cx);
                this.end_tab_drag(cx);
            }))
            .on_drop(
                cx.listener(move |this, dragged: &folders::DraggedFolder, _, cx| {
                    this.drop_folder(dragged.id(), slot, cx)
                }),
            )
    }

    /// Pins or unpins a tab of the current space. A favorite becomes a pin.
    fn toggle_pin(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.unfavorite(id, cx) {
            self.save_spaces(cx);
            self.show_toast("Moved to Pinned", cx);
            return;
        }
        let Some(index) = self.index_of(id) else {
            return;
        };
        let mut tab = self.tabs_mut().remove(index);
        tab.pinned = !tab.pinned;
        tab.folder = None;
        if tab.pinned {
            // Closing a pinned tab takes it back to where it was pinned.
            tab.url = tab.url(cx);
            tab.title = tab.title(cx);
        }
        let pinned = tab.pinned;
        let boundary = self.pinned_count();
        self.tabs_mut().insert(boundary, tab);
        self.save_spaces(cx);
        self.show_toast(if pinned { "Pinned" } else { "Unpinned" }, cx);
    }

    fn add_to_favorites(&mut self, id: u64, cx: &mut Context<Self>) {
        self.move_to_favorites(id, usize::MAX, cx);
        self.save_spaces(cx);
        self.show_toast("Added to Favorites", cx);
    }

    fn toggle_pins_collapsed(&mut self, cx: &mut Context<Self>) {
        let space = &mut self.spaces[self.current];
        space.pins_collapsed = !space.pins_collapsed;
        self.save_spaces(cx);
        cx.notify();
    }

    /// Closes the unpinned tabs of this space, all but the one showing.
    fn clear_unpinned(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let showing = self.active;
        let mut cleared = 0;
        let mut index = 0;
        let mut undo = Vec::new();
        let space = self.spaces[self.current].id;
        let tabs = &mut self.spaces[self.current].tabs;
        while index < tabs.len() {
            if tabs[index].pinned || Some(tabs[index].id) == showing {
                index += 1;
                continue;
            }
            let tab = tabs.remove(index);
            self.closed.push((tab.url(cx), tab.title(cx)));
            self.recent.retain(|recent| *recent != tab.id);
            undo.push(ClosedTab {
                tab: tab.without_its_page(cx),
                space,
                favorite: false,
                // Where it was before any of them went.
                index: index + cleared,
            });
            cleared += 1;
        }
        self.remember_closed(undo, cx);
        if cleared > 0 {
            self.show_toast(
                format!(
                    "Cleared {cleared} tab{}. ⌘Z brings {} back.",
                    if cleared == 1 { "" } else { "s" },
                    if cleared == 1 { "it" } else { "them" }
                ),
                cx,
            );
        }
        cx.notify();
    }

    // Spaces

    /// Shows another space, and in it `tab` or else the tab it showed last.
    /// The window's color blends into the new space's and its tabs slide in
    /// from the side it is on.
    fn enter_space(
        &mut self,
        index: usize,
        tab: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::debug!(target: "input", "enter space {index} from {}, peeking {}", self.current, self.peeking);
        if index >= self.spaces.len() {
            return;
        }
        if index == self.current {
            if let Some(id) = tab {
                self.activate(id, window, cx);
            }
            return;
        }
        self.close_find(window, cx);
        self.close_space_editor(window, cx);
        let from_theme = self.space().theme.clone();
        let direction = if index > self.current { 1. } else { -1. };
        self.spaces[self.current].last_active = self.active;
        self.float_videos_showing(cx);
        if let Some(webview) = self.active_webview() {
            webview.read(cx).set_hidden(true);
        }
        self.active = None;
        self.current = index;
        self.space_switch = Some(SpaceSwitch {
            start: Instant::now(),
            from_theme,
            from_offset: direction * SPACE_SLIDE_DISTANCE,
        });
        self.swipe = None;
        self.swipe_release = None;
        let next = tab
            .or(self.space().last_active)
            .filter(|id| self.in_view(*id));
        // Starting a page that is asleep or was never opened holds the app up
        // for a few frames, right where the slide moves fastest. Such a page
        // has nothing to show yet anyway, so it waits for the slide to end.
        let asleep = next.is_some_and(|id| {
            self.all_tabs()
                .any(|tab| tab.id == id && tab.webview.is_none())
        });
        match next {
            Some(id) if asleep => {
                let space = self.space().id;
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(SPACE_SWITCH).await;
                    this.update_in(cx, |this, window, cx| {
                        // Unless something else was opened, or the space left.
                        if this.active.is_none() && this.space().id == space {
                            this.activate(id, window, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
            Some(id) => self.activate(id, window, cx),
            None => self.activate_most_recent(window, cx),
        }
        self.note_shown_space(cx);
        cx.notify();
    }

    /// Cmd-Opt-Right and Cmd-Opt-Left. Like Arc, it stops at either end.
    fn step_space(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.current as isize + step;
        if next >= 0 {
            self.enter_space(next as usize, None, window, cx);
        }
    }

    /// Asks about a new space, in the middle of the window: its name, icon,
    /// color and profile. Nothing is made until that is answered.
    fn new_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not while this window is handling the key or click that asked.
        cx.defer_in(window, |this, window, cx| {
            this.open_space_dialog(false, true, window, cx)
        });
    }

    /// Asks before deleting a space, saying what goes with it. The last
    /// space cannot go.
    fn confirm_delete_space(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        let Some(space) = self.spaces.get(index) else {
            return;
        };
        if self.spaces.len() <= 1 {
            self.show_toast("The last space can't be deleted", cx);
            return;
        }
        let id = space.id;
        let message = format!("Delete “{}”?", space.name);
        let detail = match space.tabs.len() {
            0 => "It has no tabs.".to_string(),
            1 => "Its tab will be closed. ⌘⇧T reopens it.".to_string(),
            count => format!("Its {count} tabs will be closed. ⌘⇧T reopens them."),
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &message,
            Some(&detail),
            &["Delete Space", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| this.delete_space(id, window, cx))
                    .ok();
            }
        })
        .detach();
        cx.notify();
    }

    /// Deletes a space and its tabs, which can be reopened like any closed
    /// tab. Deleting the space showing moves to its neighbor first.
    fn delete_space(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.spaces.iter().position(|space| space.id == id) else {
            return;
        };
        if self.spaces.len() <= 1 {
            return;
        }
        if index == self.current {
            let neighbor = if index > 0 { index - 1 } else { 1 };
            self.enter_space(neighbor, None, window, cx);
        }
        let removed = self.spaces.remove(index);
        if self.current > index {
            self.current -= 1;
        }
        for tab in &removed.tabs {
            self.closed.push((tab.url(cx), tab.title(cx)));
            self.recent.retain(|recent| *recent != tab.id);
        }
        self.save_spaces(cx);
        self.show_toast(format!("Deleted {}", removed.name), cx);
    }

    /// Moves a tab into another space, keeping it pinned or not: at the end
    /// of that space's pins, or at the top of its Today. Outside any folder,
    /// and in the other space's profile: it does not ask first, the toast
    /// says when that reloads the page.
    fn move_tab_to_space(
        &mut self,
        id: u64,
        target: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A favorite dropped on a space becomes one of its pins.
        if self.unfavorite(id, cx) {
            self.save_spaces(cx);
        }
        let Some((space, index)) = self.find_tab(id) else {
            return;
        };
        if space == target || target >= self.spaces.len() {
            return;
        }
        let mut tab = self.spaces[space].tabs.remove(index);
        if let Some(webview) = &tab.webview {
            webview.read(cx).set_hidden(true);
        }
        tab.folder = None;
        let profile = self.spaces[target].profile.clone();
        let reloads = self.change_tab_profile(&mut tab, profile, cx);
        let boundary = self.spaces[target].pinned_count();
        self.spaces[target].tabs.insert(boundary, tab);
        if self.active == Some(id) {
            self.active = None;
            self.close_find(window, cx);
        }
        // The window follows the tab to its new space, as in Arc.
        self.enter_space(target, Some(id), window, cx);
        self.save_spaces(cx);
        let name = self.spaces[target].name.clone();
        self.show_toast(
            if reloads {
                format!("Moved to {name}. It reloads in that Space's profile.")
            } else {
                format!("Moved to {name}")
            },
            cx,
        );
    }

    /// Picks a whole new theme, blending into it without sliding the tabs.
    fn set_space_theme(&mut self, theme: SpaceTheme, cx: &mut Context<Self>) {
        if self.space().theme == theme {
            return;
        }
        self.space_switch = Some(SpaceSwitch {
            start: Instant::now(),
            from_theme: std::mem::replace(&mut self.spaces[self.current].theme, theme),
            from_offset: 0.,
        });
        self.save_spaces(cx);
        cx.notify();
    }

    /// The space switch in progress, and how far along it is.
    fn space_switch_progress(&self) -> Option<(&SpaceSwitch, f32)> {
        let switch = self.space_switch.as_ref()?;
        Some((switch, eased_since(switch.start, SPACE_SWITCH)?))
    }

    /// The window's tint gradient, top and bottom, as RGB: the current
    /// space's colors, blended from the last space's while switching.
    fn tint(&self) -> (u32, u32) {
        let (top, bottom) = self.space().theme.tint();
        match self.space_switch_progress() {
            Some((switch, t)) => {
                let (from_top, from_bottom) = switch.from_theme.tint();
                (mix_rgb(from_top, top, t), mix_rgb(from_bottom, bottom, t))
            }
            None => (top, bottom),
        }
    }

    /// The window's background: the space's theme, cross-faded from the last
    /// one while switching.
    fn render_backdrop(&self, window: &Window) -> Div {
        let size = window.viewport_size();
        let current = space_backdrop(&self.space().theme, size);
        match self.space_switch_progress() {
            Some((switch, t)) => div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .child(space_backdrop(&switch.from_theme, size))
                .child(current.opacity(t)),
            None => current,
        }
    }

    /// How far sideways the space's tabs are drawn: following a swipe,
    /// springing back from one, or sliding in after a switch.
    fn space_offset(&self) -> f32 {
        if let Some(Swipe::Sideways(offset)) = self.swipe {
            return self.rubber_band(offset);
        }
        if let Some(release) = &self.swipe_release {
            if let Some(t) = eased_since(release.start, SPACE_SWITCH) {
                return release.from * (1. - t);
            }
        }
        if let Some(switch) = &self.space_switch {
            if let Some(t) = eased_since(switch.start, SPACE_SWITCH) {
                return switch.from_offset * (1. - t);
            }
        }
        0.
    }

    /// A swipe toward a space that is not there only gives a little.
    fn rubber_band(&self, offset: f32) -> f32 {
        let has_neighbor = if offset < 0. {
            self.current + 1 < self.spaces.len()
        } else {
            self.current > 0
        };
        let offset = if has_neighbor { offset } else { offset * 0.25 };
        offset.clamp(-self.visible_sidebar_width, self.visible_sidebar_width)
    }

    /// A two-finger swipe over the sidebar moves between spaces, the tabs
    /// following the fingers until they lift. Scroll wheels have no touch
    /// phases, so they never start one; and the momentum events that come
    /// after the fingers lift are ignored, as nothing is being swiped then.
    fn on_sidebar_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(px(16.));
        let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
        log::debug!(target: "input", "sidebar scroll {:?} {dx:.1},{dy:.1}", event.touch_phase);
        match event.touch_phase {
            TouchPhase::Started => {
                // A swipe whose end was never heard is over all the same.
                if let Some(Swipe::Sideways(offset)) = self.swipe.take() {
                    self.finish_swipe(self.rubber_band(offset), window, cx);
                }
                self.swipe = Some(Swipe::Undecided { x: 0., y: 0. });
            }
            TouchPhase::Moved => match self.swipe {
                Some(Swipe::Undecided { x, y }) => {
                    let (x, y) = (x + dx, y + dy);
                    self.swipe = Some(if x.abs().max(y.abs()) < SWIPE_DECIDE {
                        Swipe::Undecided { x, y }
                    } else if x.abs() > y.abs() {
                        self.swipe_release = None;
                        Swipe::Sideways(x)
                    } else {
                        Swipe::Vertical
                    });
                    cx.notify();
                }
                Some(Swipe::Sideways(offset)) => {
                    self.swipe = Some(Swipe::Sideways(offset + dx));
                    cx.notify();
                }
                _ => {}
            },
            TouchPhase::Ended | TouchPhase::Cancelled => {
                if let Some(Swipe::Sideways(offset)) = self.swipe.take() {
                    self.finish_swipe(self.rubber_band(offset), window, cx);
                }
            }
        }
        if matches!(self.swipe, Some(Swipe::Sideways(_))) {
            cx.stop_propagation();
        }
    }

    /// Fingers swept left go to the next space, right to the previous one;
    /// a short swipe springs back.
    fn finish_swipe(&mut self, offset: f32, window: &mut Window, cx: &mut Context<Self>) {
        let target = if offset <= -SWIPE_THRESHOLD {
            Some(self.current + 1)
        } else if offset >= SWIPE_THRESHOLD {
            self.current.checked_sub(1)
        } else {
            None
        };
        match target.filter(|target| *target < self.spaces.len()) {
            Some(target) => {
                let start = Instant::now();
                self.enter_space(target, None, window, cx);
                log::debug!(target: "perf", "enter_space took {:.1}ms", start.elapsed().as_secs_f32() * 1000.);
            }
            None => {
                self.swipe_release = Some(SidebarSlide {
                    start: Instant::now(),
                    from: offset,
                });
                cx.notify();
            }
        }
    }

    /// Opens the dialog the current space is changed in.
    fn open_space_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not while this window is handling the key or click that asked.
        cx.defer_in(window, |this, window, cx| {
            this.open_space_dialog(true, true, window, cx)
        });
    }

    /// Puts the dialog away, if it is open: the space it was about is no
    /// longer the one showing.
    fn close_space_editor(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.close_space_dialog(cx);
    }

    // The sidebar's width

    /// The widest the sidebar can be in this window and still leave the page
    /// its minimum width.
    fn sidebar_max_width(window: &Window) -> f32 {
        let window_width = f32::from(window.viewport_size().width);
        // The page keeps a 10px margin from the window's right edge.
        (window_width - PAGE_MIN_WIDTH - PAGE_GAP - 10.).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
    }

    fn finish_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_drag.take().is_some() {
            crate::prefs::set_sidebar_width(self.sidebar_width);
            cx.notify();
        }
    }

    /// The gap between the sidebar and the page, all of it grabbable: drag it
    /// to resize the sidebar, double-click it to put the width back. Like
    /// Arc, the cursor is the only sign of it.
    fn render_sidebar_resize_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // From where the sidebar's content ends to the page card's edge.
        let left = self.visible_sidebar_width - SIDEBAR_RIGHT_PADDING;
        div()
            .id("sidebar-resize")
            .absolute()
            .top_0()
            .left(px(left))
            .w(px(SIDEBAR_RIGHT_PADDING + PAGE_GAP))
            .h_full()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if event.click_count == 2 {
                        this.sidebar_drag = None;
                        this.sidebar_width = SIDEBAR_WIDTH;
                        crate::prefs::set_sidebar_width(SIDEBAR_WIDTH);
                    } else {
                        this.sidebar_drag =
                            Some(f32::from(event.position.x) - this.visible_sidebar_width);
                    }
                    cx.notify();
                }),
            )
    }

    // The command bar

    /// Cmd-T opens the command bar empty, for a new tab. Cmd-L, or a click on
    /// the address, opens it on the current URL, selected so typing replaces
    /// it.
    fn open_command_bar(&mut self, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_bar(cx);
        let text = if new_tab {
            String::new()
        } else {
            let url = self.active_tab().map(|tab| tab.url(cx));
            crate::extensions::display_url(&url.unwrap_or_default())
        };
        // Most recently used first, then the rest in sidebar order.
        // Tabs in every space: picking one in another space switches to it.
        let ordered = self
            .recent
            .iter()
            .filter_map(|id| self.all_tabs().find(|tab| tab.id == *id))
            .chain(self.all_tabs().filter(|tab| !self.recent.contains(&tab.id)));
        let tabs = ordered
            .map(|tab| TabEntry {
                id: tab.id,
                title: tab.label(cx),
                page_title: tab.title(cx),
                url: crate::extensions::display_url(&tab.url(cx)),
                icon: tab.icon,
                favicon: tab.favicon.clone(),
            })
            .collect();
        // Cmd-L grows the bar out of the sidebar's address, the way Arc does:
        // it opens exactly over the field, at its size, and widens from
        // there. The field sits under the traffic-light strip, inset like
        // the rest of the sidebar, and further in while the sidebar floats.
        // With the sidebar hidden there is nothing to grow out of, so the
        // bar centers.
        let inset = self.sidebar_inset;
        let right =
            SIDEBAR_RIGHT_PADDING + (10. - SIDEBAR_RIGHT_PADDING) * inset / FLOATING_SIDEBAR_INSET;
        let field = self.visible_sidebar_width - 10. - right;
        let anchor = (!new_tab && self.sidebar_visible()).then(|| {
            (
                gpui::point(px(inset + 10.), px(TITLEBAR_HEIGHT - inset + 2.)),
                field,
            )
        });
        // History is the profile's, so the bar completes from this space's.
        let profile = profile_key(self.space().profile.as_deref());
        let theme = self.space().theme.clone();
        let private = self.is_private();
        let bar =
            cx.new(|cx| CommandBar::new(text, new_tab, anchor, tabs, profile, private, theme, cx));

        // A borderless, see-through window exactly over this one: the bar can
        // then float above a windowed page, which this window cannot draw over.
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(window.bounds())),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id: window.display(cx).map(|display| display.id()),
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        let over = crate::window_chrome::screen_frame(window);
        let opened = cx.open_window(options, {
            let bar = bar.clone();
            move |window, cx| {
                crate::window_chrome::lay_over(window, over, cx);
                bar.update(cx, |bar, cx| bar.attach(window, cx));
                bar
            }
        });
        match opened {
            Ok(handle) => {
                let subscription = cx.subscribe_in(&bar, window, Self::on_command_bar_event);
                self.command_bar = Some((handle, subscription));
                // Once the bar has shown over the field it came out of, the
                // field goes, until the bar is on its way back.
                if anchor.is_some() {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        this.update(cx, |this, cx| {
                            let same = this
                                .command_bar
                                .as_ref()
                                .is_some_and(|(open, _)| *open == handle);
                            if same {
                                this.address_hidden = true;
                                cx.notify();
                            }
                        })
                        .ok();
                    })
                    .detach();
                }
            }
            Err(error) => log::error!("could not open the command bar: {error}"),
        }
    }

    /// Closes the command bar's window there and then, and that of one
    /// still on its way out.
    fn close_command_bar(&mut self, cx: &mut Context<Self>) {
        self.address_hidden = false;
        let bars = [self.command_bar.take(), self.leaving_command_bar.take()];
        for (handle, _) in bars.into_iter().flatten() {
            close_overlay(handle.into(), cx);
        }
    }

    fn on_command_bar_event(
        &mut self,
        _: &Entity<CommandBar>,
        event: &CommandBarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, CommandBarEvent::Closed) {
            // The bar has gone back into the address, and closes its window
            // itself. One opened since is another bar, and stays.
            self.leaving_command_bar = None;
            return;
        }
        // The browser goes on at once, with the keyboard, while the bar
        // finishes going away over it.
        if let Some((handle, _)) = self.leaving_command_bar.take() {
            close_overlay(handle.into(), cx);
        }
        self.leaving_command_bar = self.command_bar.take();
        self.address_hidden = false;
        window.activate_window();
        match event {
            CommandBarEvent::Open { url, new_tab } => {
                match (own_page(url), new_tab, self.active_webview()) {
                    (Some(name), _, _) => self.open_own_page(name, window, cx),
                    (None, false, Some(webview)) => {
                        self.clear_active_crash(cx);
                        webview.read(cx).load_url(url);
                        self.focus_page(window, cx);
                    }
                    _ => self.open_tab(url.clone(), window, cx),
                }
            }
            CommandBarEvent::SwitchToTab(id) => self.activate(*id, window, cx),
            CommandBarEvent::CopyAnswer(answer) => {
                cx.write_to_clipboard(ClipboardItem::new_string(answer.clone()));
                self.show_toast(format!("Copied {answer}"), cx);
                self.focus_page(window, cx);
            }
            CommandBarEvent::Run(action) => {
                self.focus_page(window, cx);
                window.dispatch_action(action.boxed_clone(), cx);
            }
            CommandBarEvent::Dismissed => self.focus_page(window, cx),
            CommandBarEvent::Closed => {}
        }
        cx.notify();
    }

    fn focus_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_webview() {
            Some(webview) => window.focus(&webview.focus_handle(cx), cx),
            None => window.focus(&self.root_focus, cx),
        }
    }

    // Find in page

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_webview().is_none() {
            return;
        }
        match self.find.as_mut() {
            // Cmd-F again selects the query, ready to be replaced.
            Some(find) => find.all_selected = true,
            None => self.find = Some(LineEdit::new(String::new(), false)),
        }
        window.focus(&self.find_focus, cx);
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_none() {
            return;
        }
        if let Some(webview) = self.active_webview() {
            webview.read(cx).stop_finding();
        }
        if self.find_focus.is_focused(window) {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let (Some(find), Some(webview)) = (self.find.as_ref(), self.active_webview()) else {
            return;
        };
        webview.read(cx).find(&find.text, forward);
    }

    fn on_find_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        match find.handle_key(&event.keystroke) {
            EditOutcome::Submit { reverse } => self.find_step(!reverse, cx),
            EditOutcome::Cancel => self.close_find(window, cx),
            EditOutcome::Edited => {
                self.find_step(true, cx);
                cx.notify();
            }
            EditOutcome::Ignored => {}
        }
    }

    // Clipboard and editing

    /// Copy, paste and friends go to whichever field has focus, and to the page
    /// otherwise.
    fn edit(&mut self, command: EditCommand, window: &mut Window, cx: &mut Context<Self>) {
        let field = if self.find_focus.is_focused(window) {
            self.find.as_mut()
        } else if self.folder_edit_focus.is_focused(window) {
            self.folder_edit.as_mut().map(|(_, edit)| edit)
        } else if self.tab_edit_focus.is_focused(window) {
            self.tab_edit.as_mut().map(|(_, edit)| edit)
        } else {
            None
        };
        let Some(field) = field else {
            if let Some(webview) = self.active_webview() {
                webview.read(cx).edit(command);
            }
            return;
        };

        match command {
            EditCommand::Copy => {
                cx.write_to_clipboard(ClipboardItem::new_string(field.text.clone()));
            }
            EditCommand::Cut => {
                cx.write_to_clipboard(ClipboardItem::new_string(std::mem::take(&mut field.text)));
                field.all_selected = false;
            }
            EditCommand::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    field.insert(&text);
                }
            }
            EditCommand::SelectAll => field.all_selected = true,
            EditCommand::Undo | EditCommand::Redo => {}
        }
        if self.find_focus.is_focused(window) && command != EditCommand::Copy {
            self.find_step(true, cx);
        }
        cx.notify();
    }

    fn copy_url(&mut self, markdown: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        // Only the copy loses its trackers; the page keeps its address.
        let url = crate::url::strip_tracking(&tab.url(cx));
        let text = if markdown {
            // Brackets in a title would end the link text early.
            let title = tab.title(cx).replace('[', "(").replace(']', ")");
            format!("[{title}]({url})")
        } else {
            url
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(
            if markdown {
                "Copied as Markdown"
            } else {
                "Copied URL"
            },
            cx,
        );
    }

    /// Opens the clipboard's text in this tab: as an address if it is one,
    /// otherwise as a search, the way the command bar does on Enter.
    fn paste_and_go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let engine = crate::settings::current().engine();
        let Some(mut url) = crate::url::normalize_url(&text, &engine) else {
            return;
        };
        // Any page can put text on the clipboard, and a javascript: address
        // would run in whatever site this tab shows, so it is searched for.
        if crate::url::is_script_url(&url) {
            url = engine.url(text.trim());
        }
        match (own_page(&url), self.active_webview()) {
            (Some(name), _) => self.open_own_page(name, window, cx),
            (None, Some(webview)) => {
                self.clear_active_crash(cx);
                webview.read(cx).load_url(&url);
                self.focus_page(window, cx);
            }
            (None, None) => self.open_tab(url, window, cx),
        }
        cx.notify();
    }

    fn show_toast(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let text = text.into();
        // The only trace of a toast outside the window, for the smoke test.
        log::debug!("toast: {text}");
        self.toast = Some(text);
        self.toast_generation += 1;
        let generation = self.toast_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1600))
                .await;
            this.update(cx, |this, cx| {
                if this.toast_generation == generation {
                    this.toast = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn with_page(&self, cx: &mut Context<Self>, f: impl FnOnce(&Webview)) {
        if let Some(webview) = self.active_webview() {
            f(webview.read(cx));
        }
    }

    /// Like `with_page`, for moving the page somewhere: a crashed page comes
    /// back to life doing that.
    fn navigate_page(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&Webview)) {
        self.clear_active_crash(cx);
        self.with_page(cx, f);
    }

    // Rendering

    /// A round, borderless icon button that turns to glass under the pointer.
    /// When `enabled` is false it is dimmed and clicking does nothing.
    fn icon_button(
        &self,
        id: impl Into<ElementId>,
        icon_name: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let button = self.bare_icon_button(id, icon_name, enabled, cx, on_click);
        if enabled {
            button
                .hover(|style| style.bg(rgba(colors().glass_hover)))
                .active(|style| style.bg(rgba(colors().glass_active)))
        } else {
            button
        }
    }

    /// An icon button with no glass under the pointer: what [`Self::icon_button`]
    /// is made from.
    fn bare_icon_button(
        &self,
        id: impl Into<ElementId>,
        icon_name: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let base = div()
            .id(id.into())
            .role(Role::Button)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(28.))
            .rounded(px(8.))
            // Inside a drag handle, a press on a button must not move the window.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(icon(
                icon_name,
                if enabled {
                    rgba(colors().text_dim)
                } else {
                    rgba(colors().text_faint)
                },
            ));

        if enabled {
            base.cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    on_click(this, window, cx)
                }))
        } else {
            base
        }
    }

    /// A button on a tab's row: close, unload, remove. The row is already
    /// lit under the pointer, so the button lights a small tile of its own,
    /// brighter than the row, and its icon with it: which of the row's
    /// buttons a press would land on, and that it is not the tab itself.
    fn tab_button(
        &self,
        id: impl Into<ElementId>,
        icon_name: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        const GROUP: &str = "tab-button";
        let symbol = gpui::svg()
            .path(SharedString::from(format!("icons/{icon_name}.svg")))
            .size(px(16.))
            .flex_shrink_0()
            .text_color(rgba(colors().text_dim))
            .group_hover(GROUP, |style| style.text_color(rgba(colors().text)));
        div()
            .id(id.into())
            .role(Role::Button)
            .group(GROUP)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(28.))
            .cursor_pointer()
            // A press on a button must not start dragging the tab.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                on_click(this, window, cx)
            }))
            .child(
                div()
                    .id("tile")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.))
                    .rounded(px(6.))
                    .group_hover(GROUP, |style| style.bg(rgba(colors().glass_active)))
                    .group_active(GROUP, |style| style.bg(rgba(colors().glass_hover)))
                    .child(symbol),
            )
    }

    fn render_sidebar_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        self.icon_button(
            "sidebar",
            if self.show_sidebar {
                "layout-sidebar-left-collapse"
            } else {
                "layout-sidebar-left-expand"
            },
            true,
            cx,
            |this, _, cx| this.toggle_sidebar(cx),
        )
        .aria_label(if self.show_sidebar {
            "Hide Sidebar"
        } else {
            "Show Sidebar"
        })
    }

    /// Back, forward, and reload/stop.
    fn render_nav_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (can_go_back, can_go_forward, has_page) = match self.active_webview() {
            Some(webview) => {
                let webview = webview.read(cx);
                (webview.can_go_back(), webview.can_go_forward(), true)
            }
            None => (false, false, false),
        };

        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .child(
                self.icon_button("back", "arrow-left", can_go_back, cx, |this, _, cx| {
                    this.navigate_page(cx, |page| page.go_back())
                })
                .aria_label("Back"),
            )
            .child(
                self.icon_button(
                    "forward",
                    "arrow-right",
                    can_go_forward,
                    cx,
                    |this, _, cx| this.navigate_page(cx, |page| page.go_forward()),
                )
                .aria_label("Forward"),
            )
            .child(self.render_reload_button(has_page, cx))
    }

    /// Reload, as Arc has it: an arrow going round, which a press turns a
    /// little way to the right and lets fall back. Pressed while the page
    /// loads, it stops the load.
    fn render_reload_button(&self, has_page: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let color = if has_page {
            colors().text_dim
        } else {
            colors().text_faint
        };
        let arrow = gpui::svg()
            .path("icons/arrow-clockwise.svg")
            .size(px(16.))
            .flex_shrink_0()
            .text_color(rgba(color));
        let nudged = self
            .reload_pressed
            .filter(|(at, _)| at.elapsed() < RELOAD_NUDGE);
        let arrow = match nudged {
            // Each press its own, so one straight after another starts over.
            Some((_, press)) => arrow
                .with_animation(
                    ElementId::NamedInteger("reload-nudge".into(), press),
                    Animation::new(RELOAD_NUDGE),
                    |arrow, along| {
                        let turn = gpui::percentage(RELOAD_NUDGE_TURN * nudge(along));
                        arrow.with_transformation(gpui::Transformation::rotate(turn))
                    },
                )
                .into_any_element(),
            None => arrow.into_any_element(),
        };
        let button = div()
            .id("reload")
            .role(Role::Button)
            .aria_label("Reload")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(28.))
            .rounded(px(8.))
            // Inside a drag handle, a press on a button must not move the window.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(arrow);
        if !has_page {
            return button;
        }
        button
            .cursor_pointer()
            .hover(|style| style.bg(rgba(colors().glass_hover)))
            .active(|style| style.bg(rgba(colors().glass_active)))
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.navigate_page(cx, |page| {
                    if page.is_loading() {
                        page.stop();
                    } else {
                        page.reload();
                    }
                });
                // Drawn again when the nudge is over, to come to rest.
                let press = this.reload_pressed.map_or(0, |(_, press)| press + 1);
                this.reload_pressed = Some((Instant::now(), press));
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(RELOAD_NUDGE).await;
                    this.update(cx, |_, cx| cx.notify()).ok();
                })
                .detach();
            }))
    }

    /// The strip at the top of the sidebar. It drags the window.
    ///
    /// Windowed, it leaves room for the traffic lights and keeps every button
    /// on the right. Fullscreen has no traffic lights, so the sidebar toggle
    /// takes their place on the left.
    fn render_titlebar(&self, layout: SidebarLayout, cx: &mut Context<Self>) -> impl IntoElement {
        let strip = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.))
            // Inset from the top, it loses the inset twice to stay centered
            // on the traffic lights.
            .h(px(TITLEBAR_HEIGHT - 2. * self.sidebar_inset))
            .on_mouse_down(MouseButton::Left, window_drag_handle);
        match layout {
            SidebarLayout::Fullscreen => strip
                .child(self.render_sidebar_toggle(cx))
                .child(div().flex_1())
                .child(self.render_nav_buttons(cx)),
            SidebarLayout::Window => strip
                .justify_end()
                .pl(px(TRAFFIC_LIGHTS_WIDTH - self.sidebar_inset))
                .child(self.render_sidebar_toggle(cx))
                .child(self.render_nav_buttons(cx)),
        }
    }

    /// The text of a field being edited, with a caret, or with the whole text
    /// highlighted when it is all selected.
    fn render_field_text(edit: &LineEdit, placeholder: &'static str) -> Div {
        let caret = div()
            .flex_shrink_0()
            .w(px(1.5))
            .h(px(16.))
            .bg(rgba(colors().accent));
        if edit.text.is_empty() {
            return div().flex().items_center().min_w_0().child(caret).child(
                div()
                    .pl(px(2.))
                    .text_color(rgba(colors().text_faint))
                    .child(placeholder),
            );
        }
        let text = div()
            .min_w_0()
            .truncate()
            .text_color(rgba(colors().text))
            .child(SharedString::from(edit.text.clone()));
        if edit.all_selected {
            div()
                .flex()
                .min_w_0()
                .child(text.px(px(2.)).rounded(px(4.)).bg(rgba(colors().selection)))
        } else {
            div()
                .flex()
                .items_center()
                .min_w_0()
                .child(text)
                .child(caret)
        }
    }

    /// The address pill, as Arc has it: the page's host and nothing before
    /// it, or a magnifying glass and a prompt when there is no page. The
    /// page's controls wait at the far end until the pointer is on the pill.
    /// Clicking it opens the command bar on the URL, as Cmd-L does.
    fn render_address_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let url = self.active_tab().map(|tab| tab.url(cx)).unwrap_or_default();
        let url = crate::extensions::display_url(&url);
        let empty = url.is_empty();
        glass(div())
            .id("address")
            .role(Role::Button)
            .aria_label(if empty {
                SharedString::from("Search or enter address")
            } else {
                SharedString::from(format!("Address: {url}"))
            })
            .group(ADDRESS_GROUP)
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .h(px(34.))
            .pl(px(if empty { 10. } else { 12. }))
            .pr(px(4.))
            .rounded(px(10.))
            .cursor_pointer()
            .hover(|style| style.bg(rgba(colors().glass_hover)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.open_command_bar(false, window, cx)))
            .when(self.address_hidden, |pill| pill.opacity(0.))
            .when(empty, |pill| {
                pill.child(icon("search", rgba(colors().text_faint)))
            })
            // With the pointer on an extension's bubble, its name.
            .child(div().flex_1().min_w_0().map(|text| {
                match self.extension_label() {
                    Some(name) => text.child(
                        div()
                            .truncate()
                            .text_size(px(14.))
                            .text_color(rgba(colors().text_dim))
                            .child(name),
                    ),
                    None => text.child(Self::render_url(&url)),
                }
            }))
            .children(self.render_site_info_button(cx).filter(|_| !empty))
            .child(self.render_extensions_button(cx))
    }

    /// What a tab shows in place of its icon while its page loads: an arc
    /// that turns.
    fn render_loading_mark(id: u64, color: gpui::Hsla) -> AnyElement {
        gpui::svg()
            .path("icons/loader.svg")
            .size(px(16.))
            .flex_shrink_0()
            .text_color(color)
            .with_animation(
                ElementId::NamedInteger("tab-loading".into(), id),
                Animation::new(Duration::from_millis(850)).repeat(),
                |arc, turned| {
                    arc.with_transformation(gpui::Transformation::rotate(gpui::percentage(turned)))
                },
            )
            .into_any_element()
    }

    /// The page's favicon, or the tab's Tabler icon until one has loaded.
    fn render_tab_icon(tab: &Tab, color: gpui::Hsla) -> AnyElement {
        match &tab.favicon {
            Some(favicon) => gpui::img(ImageSource::Render(favicon.clone()))
                .size(px(16.))
                .flex_shrink_0()
                .rounded(px(3.))
                .into_any_element(),
            None => icon(tab.icon, color).into_any_element(),
        }
    }

    /// A tab in the sidebar. The active one is raised into a glass pane. On
    /// hover a Today tab offers to close, and a pinned tab to unload, while
    /// it is loaded, and to go away.
    fn render_tab_row(&self, tab: &Tab, cx: &mut Context<Self>) -> AnyElement {
        // Two tabs that show together share a row, a half each.
        let partner = self
            .row_partner(tab.id)
            .and_then(|partner| self.all_tabs().find(|other| other.id == partner));
        match partner {
            Some(partner) => self.render_split_row(tab, partner, cx),
            // With another tab held over it, the row shows the split to be.
            None if self.split_target() == Some(tab.id) => self.render_split_preview_row(tab, cx),
            None => self.render_lone_tab_row(tab, cx).into_any_element(),
        }
    }

    fn render_lone_tab_row(&self, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement {
        let id = tab.id;
        let selected = self.shows_tab(id);
        let loaded = tab.webview.is_some();
        let group = SharedString::from(format!("tab-{id}"));
        let label_color = if selected {
            rgba(colors().text)
        } else if loaded || !tab.pinned {
            rgba(colors().text_dim)
        } else {
            // A pinned tab that is not loaded yet.
            rgba(colors().text_faint)
        };

        let row = if selected {
            glass(div())
        } else {
            div().border_1().border_color(gpui::transparent_black())
        };
        let dragged = DraggedTab {
            id,
            title: SharedString::from(tab.label(cx)),
            icon: tab.icon,
            favicon: tab.favicon.clone(),
            ground: self.space().theme.tint().0,
            joining: self.tab_joining(),
        };
        let row = Self::tab_drop_zone(row, DropSlot::Tab(id), cx);
        row.id(ElementId::NamedInteger("tab".into(), id))
            .role(Role::Tab)
            .aria_label(self.tab_accessible_label(tab, cx))
            .aria_selected(selected)
            .on_drag(dragged, {
                // Where in it the pointer has hold of it: what a drag's
                // moves carry is this value, not the view made here.
                let held = self.tab_grab();
                move |dragged, grab, _, cx| {
                    held.set(grab);
                    cx.new(|_| dragged.clone())
                }
            })
            // The dragged tab shows faded where it would land.
            .when(self.dragging_tab == Some(id), |row| row.opacity(0.35))
            // Lit while another tab is held over it, to split with it.
            .when(self.split_target() == Some(id), |row| {
                row.bg(rgba(colors().glass_active))
                    .border_color(rgba(colors().text_faint))
            })
            .group(group.clone())
            .flex()
            .items_center()
            .gap_2()
            .h(px(34.))
            .pl_2()
            // A button's tile is 3px inside its 28px, and the row has a 1px
            // border: 6px from the tile to the row's edge, as above and below.
            .pr(px(2.))
            .rounded(px(10.))
            .text_sm()
            .text_color(label_color)
            .when(!selected, |this| {
                this.cursor_pointer()
                    .hover(|style| style.bg(rgba(colors().glass)))
                    .active(|style| style.bg(rgba(colors().glass_hover)))
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    // A click in the name being typed is not a click on the tab.
                    if this.is_renaming_tab(id) {
                        return;
                    }
                    log::debug!(target: "input", "tab {id} clicked");
                    if event.click_count() == 2 {
                        this.start_tab_rename(id, window, cx);
                    } else {
                        this.activate(id, window, cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event, _, cx| this.open_tab_menu(id, event, cx)),
            )
            .when(self.tab_menu_is_on(id), |row| {
                row.bg(rgba(colors().glass_hover))
            })
            // A turning arc where the icon is while the tab's page loads.
            .child(match tab.webview.as_ref() {
                Some(page) if page.read(cx).is_loading() => {
                    Self::render_loading_mark(id, label_color.into())
                }
                _ => Self::render_tab_icon(tab, label_color.into()),
            })
            .child(self.render_tab_label(tab, cx))
            .children(self.render_request_mark(tab, cx))
            .children(Self::render_call_indicator(tab, cx))
            .children(self.render_crash_mark(tab, cx))
            .children(self.render_unread_badge(tab, cx))
            .children(self.render_audio_button(tab, cx))
            .when(!tab.pinned, |this| {
                this.child(
                    div()
                        .invisible()
                        .group_hover(group, |style| style.visible())
                        .child(
                            self.tab_button(
                                ElementId::NamedInteger("close-tab".into(), id),
                                "x",
                                cx,
                                move |this, window, cx| this.close_tab(id, window, cx),
                            )
                            .aria_label("Close Tab"),
                        ),
                )
            })
            // Two buttons would cut long titles short, so they take no room
            // until they show. `group_hover` can't do that: it is not applied
            // during layout.
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_tab = Some(id);
                } else if this.hovered_tab == Some(id) {
                    this.hovered_tab = None;
                }
                cx.notify();
            }))
            .when(
                tab.pinned && self.hovered_tab == Some(id) && self.dragging_tab.is_none(),
                |this| {
                    // One element, so the row's gap does not come between the
                    // two: their tiles sit as far apart as from the row's edge.
                    this.child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .when(loaded, |buttons| {
                                buttons.child(
                                    self.tab_button(
                                        ElementId::NamedInteger("unload-tab".into(), id),
                                        "minus",
                                        cx,
                                        move |this, window, cx| this.close_tab(id, window, cx),
                                    )
                                    .aria_label("Unload Tab"),
                                )
                            })
                            .child(
                                self.tab_button(
                                    ElementId::NamedInteger("remove-pin".into(), id),
                                    "x",
                                    cx,
                                    move |this, window, cx| this.remove_tab(id, window, cx),
                                )
                                .aria_label("Remove Pin"),
                            ),
                    )
                },
            )
    }

    fn open_tab_menu(&mut self, id: u64, event: &MouseDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.tab_menu = Some((id, event.position));
        cx.notify();
    }

    fn tab_menu_is_on(&self, id: u64) -> bool {
        self.tab_menu.is_some_and(|(menu, _)| menu == id)
    }

    /// What a screen reader calls a tab: its name in the sidebar, or its
    /// address when it has none.
    fn tab_accessible_label(&self, tab: &Tab, cx: &App) -> SharedString {
        let label = self.row_title(tab, cx);
        if label.trim().is_empty() {
            SharedString::from(tab.url(cx))
        } else {
            SharedString::from(label)
        }
    }

    /// The space's favorites: a grid of icons above its pins, four to a row.
    /// While a tab is dragged with none yet,
    /// there is somewhere to drop it.
    fn render_favorites(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let favorites = &self.space().favorites;
        if favorites.is_empty() {
            return self.dragging_tab.is_some().then(|| {
                Self::tab_drop_zone(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .h(px(FAVORITE_HEIGHT))
                        .mb(px(4.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(rgba(colors().stroke))
                        .text_xs()
                        .text_color(rgba(colors().text_faint))
                        .child("Drop here for Favorites"),
                    DropSlot::FavoritesEnd,
                    cx,
                )
                .into_any_element()
            });
        }
        let columns = favorites.len().min(FAVORITE_COLUMNS) as u16;
        Some(
            div()
                .id("favorites")
                .role(Role::TabList)
                .aria_label("Favorites")
                .grid()
                .grid_cols(columns)
                .flex_shrink_0()
                .gap(px(6.))
                .mb(px(4.))
                .children(favorites.iter().map(|tab| self.render_favorite(tab, cx)))
                .into_any_element(),
        )
    }

    /// A favorite: the site's icon on a tile, faint until it is loaded.
    fn render_favorite(&self, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement {
        let id = tab.id;
        let selected = self.active == Some(id);
        let shown_icon: AnyElement = match &tab.favicon {
            Some(favicon) => gpui::img(ImageSource::Render(favicon.clone()))
                .size(px(20.))
                .rounded(px(4.))
                .into_any_element(),
            None => icon(tab.icon, rgba(colors().text_dim)).into_any_element(),
        };
        let tile = if selected {
            glass(div())
        } else {
            div()
                .border_1()
                .border_color(gpui::transparent_black())
                .bg(rgba(colors().glass))
        };
        let dragged = DraggedTab {
            id,
            title: SharedString::from(tab.label(cx)),
            icon: tab.icon,
            favicon: tab.favicon.clone(),
            ground: self.space().theme.tint().0,
            joining: self.tab_joining(),
        };
        Self::tab_drop_zone(tile, DropSlot::Favorite(id), cx)
            .id(ElementId::NamedInteger("favorite".into(), id))
            .role(Role::Tab)
            .aria_label(self.tab_accessible_label(tab, cx))
            .aria_selected(selected)
            .on_drag(dragged, {
                // Where in it the pointer has hold of it: what a drag's
                // moves carry is this value, not the view made here.
                let held = self.tab_grab();
                move |dragged, grab, _, cx| {
                    held.set(grab);
                    cx.new(|_| dragged.clone())
                }
            })
            .when(self.dragging_tab == Some(id), |tile| tile.opacity(0.35))
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .min_w_0()
            .h(px(FAVORITE_HEIGHT))
            .rounded(px(10.))
            .cursor_pointer()
            .when(!selected, |tile| {
                tile.hover(|style| style.bg(rgba(colors().glass_hover)))
                    .active(|style| style.bg(rgba(colors().glass_active)))
            })
            .when(self.tab_menu_is_on(id), |tile| {
                tile.bg(rgba(colors().glass_active))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.activate(id, window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event, _, cx| this.open_tab_menu(id, event, cx)),
            )
            .child(
                div()
                    .when(tab.webview.is_none() || tab.crashed.is_some(), |unloaded| {
                        unloaded.opacity(0.6)
                    })
                    .child(shown_icon),
            )
            .children(
                self.render_request_mark(tab, cx)
                    .map(|mark| div().absolute().top(px(5.)).right(px(5.)).child(mark))
                    // The unread count takes the same corner, when nothing
                    // more pressing is there.
                    .or_else(|| {
                        self.render_unread_badge(tab, cx)
                            .map(|badge| div().absolute().top(px(3.)).right(px(3.)).child(badge))
                    }),
            )
    }

    /// What a right-click on a tab offers. It floats where the tab was
    /// clicked, kept inside the sidebar: a windowed page would cover it.
    fn render_tab_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (id, position) = self.tab_menu?;
        let tab = self.all_tabs().find(|tab| tab.id == id)?;
        let favorite = self.favorite_index(id).is_some();
        let (loaded, pinned) = (tab.webview.is_some(), tab.pinned);
        let split = self.links.splits.partner(id).is_some();
        let can_split = !favorite && !split && self.active.is_some_and(|active| active != id);
        let in_folder = tab.folder.is_some();
        let left = position
            .x
            .min(px(self.visible_sidebar_width - TAB_MENU_WIDTH - 6.))
            .max(px(6.));
        let action = |run: fn(&mut Self, u64, &mut Window, &mut Context<Self>)| {
            cx.listener(move |this: &mut Self, _: &gpui::ClickEvent, window, cx| {
                this.tab_menu = None;
                run(this, id, window, cx);
                cx.notify();
            })
        };
        let (remove_label, remove_danger): (&'static str, bool) = if favorite {
            ("Remove Favorite", true)
        } else if pinned {
            ("Remove Pin", true)
        } else {
            ("Close Tab", false)
        };
        let menu = menu_surface()
            .id("tab-menu")
            .role(Role::Menu)
            .occlude()
            .w(px(TAB_MENU_WIDTH))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.tab_menu = None;
                cx.notify();
            }))
            .when(pinned && loaded, |menu| {
                menu.child(
                    menu_item("tab-menu-unload", "minus", "Unload Tab", false).on_click(action(
                        |this, id, window, cx| this.close_tab(id, window, cx),
                    )),
                )
            })
            // A favorite is only an icon, so it has no name to show.
            .when(!favorite, |menu| {
                menu.child(
                    menu_item("tab-menu-rename", "pencil", "Rename", false).on_click(action(
                        |this, id, window, cx| this.start_tab_rename(id, window, cx),
                    )),
                )
                .child(
                    menu_item("tab-menu-favorite", "star", "Add to Favorites", false)
                        .on_click(action(|this, id, _, cx| this.add_to_favorites(id, cx))),
                )
            })
            .child(
                menu_item("tab-menu-duplicate", "copy", "Duplicate Tab", false).on_click(action(
                    |this, id, window, cx| this.duplicate_tab(id, window, cx),
                )),
            )
            .when(can_split, |menu| {
                menu.child(
                    menu_item(
                        "tab-menu-split",
                        "layout-columns",
                        "Open in Split View",
                        false,
                    )
                    .on_click(action(|this, id, window, cx| {
                        this.split_with(id, window, cx)
                    })),
                )
            })
            .when(split, |menu| {
                menu.child(
                    menu_item(
                        "tab-menu-separate",
                        "layout-columns",
                        "Separate Split View",
                        false,
                    )
                    .on_click(action(|this, id, _, cx| this.separate_split(id, cx))),
                )
            })
            .when(pinned && !favorite, |menu| {
                menu.child(
                    menu_item("tab-menu-folder", "folder", "New folder", false).on_click(action(
                        |this, id, window, cx| this.new_folder_around(id, window, cx),
                    )),
                )
            })
            .when(in_folder, |menu| {
                menu.child(
                    menu_item("tab-menu-unfile", "folder", "Move out of folder", false)
                        .on_click(action(|this, id, _, cx| this.move_out_of_folder(id, cx))),
                )
            })
            .child(
                menu_item(
                    "tab-menu-pin",
                    "pin",
                    if favorite {
                        "Move to Pinned"
                    } else if pinned {
                        "Unpin"
                    } else {
                        "Pin Tab"
                    },
                    false,
                )
                .on_click(action(|this, id, _, cx| this.toggle_pin(id, cx))),
            )
            .child(menu_separator())
            .child(
                menu_item(
                    "tab-menu-remove",
                    if remove_danger { "trash" } else { "x" },
                    remove_label,
                    remove_danger,
                )
                .on_click(action(|this, id, window, cx| {
                    this.remove_tab(id, window, cx)
                })),
            );
        Some(gpui::deferred(
            gpui::anchored()
                .position(point(left, position.y))
                .snap_to_window_with_margin(px(8.))
                .child(menu),
        ))
    }

    fn render_sidebar(&self, layout: SidebarLayout, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            // Without flex_shrink_0 the sidebar gets squeezed: the webview element
            // reports no intrinsic width, so the flex_1 sibling takes the space.
            .flex_shrink_0()
            .w(px(self.visible_sidebar_width))
            .h_full()
            .pl(px(10.))
            // Floating, its right edge is the card's own, so it is padded like
            // the left; kept open, the gap to the page pads it too.
            .pr(px(SIDEBAR_RIGHT_PADDING
                + (10. - SIDEBAR_RIGHT_PADDING) * self.sidebar_inset
                    / FLOATING_SIDEBAR_INSET))
            .pb(px(10.))
            .gap(px(2.))
            .drag_over::<gpui::ExternalPaths>(|style, _, _, _| style.bg(rgba(colors().glass_hover)))
            .on_drop(cx.listener(Self::open_dropped_files))
            .child(self.render_titlebar(layout, cx))
            .child(self.render_address_bar(cx))
            .child(div().h(px(6.)))
            .children(self.render_favorites(cx))
            .child(self.render_space_tabs(cx))
            .children(self.render_downloads(cx))
            .children(self.render_sharing(cx))
            .children(self.render_media_controls(cx))
            .child(self.render_space_switcher(cx))
            .children(self.render_tab_menu(cx))
            .children(self.render_folder_menu(cx))
            .children(self.render_extensions_menu(cx))
    }

    /// The current space: its pinned tabs, a
    /// divider that clears Today, and Today's tabs. It slides sideways when
    /// the space changes, and follows the fingers during a swipe.
    fn render_space_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let today = &self.tabs()[self.pinned_count()..];
        let shown_pins = self.pin_rows();
        let offset = self.space_offset();

        let tabs = div()
            .id("space-tabs")
            .role(Role::TabList)
            .aria_label("Tabs")
            .overflow_y_scroll()
            .relative()
            .left(px(offset))
            .opacity((1. - offset.abs() / 160.).clamp(0.25, 1.))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(2.))
            // Above the first pin, a place to drop a tab while one is dragged.
            // It lies over the rows' edge and takes no room of its own: the
            // list stays where it is when a drag begins.
            .when(cx.has_active_drag(), |this| {
                this.child(Self::edge_drop_zone(DropSlot::PinnedStart, 0., cx))
            })
            .children(self.render_pin_rows(&shown_pins, cx))
            // Below every folder, a tab can drop back out of them.
            .when(cx.has_active_drag() && !shown_pins.is_empty(), |this| {
                this.child(Self::edge_drop_zone(DropSlot::PinnedEnd, -5., cx))
            })
            // While a tab is dragged there is somewhere to drop it to pin it,
            // even with nothing pinned yet or the pins folded away.
            .when(
                shown_pins.is_empty() && self.dragging_tab.is_some(),
                |this| {
                    this.child(Self::tab_drop_zone(
                        div()
                            .flex()
                            .items_center()
                            .h(px(34.))
                            .px_2()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(rgba(colors().stroke))
                            .text_xs()
                            .text_color(rgba(colors().text_faint))
                            .child("Drop here to pin"),
                        DropSlot::PinnedStart,
                        cx,
                    ))
                },
            )
            .child(Self::tab_drop_zone(
                // The tab showing stays, so it alone is nothing to clear.
                self.render_today_divider(today.iter().any(|tab| Some(tab.id) != self.active), cx),
                DropSlot::TodayStart,
                cx,
            ))
            .child(Self::tab_drop_zone(
                div()
                    .id("new-tab")
                    .role(Role::Button)
                    .aria_label("New Tab")
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(34.))
                    .px_2()
                    .rounded(px(10.))
                    .text_sm()
                    .text_color(rgba(colors().text_faint))
                    .cursor_pointer()
                    .hover(|style| {
                        style
                            .bg(rgba(colors().glass))
                            .text_color(rgba(colors().text_dim))
                    })
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_command_bar(true, window, cx)),
                    )
                    .child(icon("plus", rgba(colors().text_faint)))
                    .child("New Tab"),
                DropSlot::TodayStart,
                cx,
            ))
            .children(
                today
                    .iter()
                    .filter(|tab| self.has_own_row(tab.id))
                    .map(|tab| self.render_tab_row(tab, cx)),
            )
            // Pushes the switcher down, and drags the window like a titlebar.
            // Dropping a tab here sends it to the bottom of Today.
            .child(Self::tab_drop_zone(
                div()
                    .flex_1()
                    .min_h(px(12.))
                    .on_mouse_down(MouseButton::Left, window_drag_handle),
                DropSlot::TodayEnd,
                cx,
            ));
        // The swipe is heard by a frame that stays put. Heard by the tabs
        // themselves, they slid out from under the pointer mid-swipe and never
        // learned that the fingers had lifted.
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_scroll_wheel(cx.listener(Self::on_sidebar_scroll))
            .child(tabs)
    }

    /// A space's icon or emoji, or a dot in its color when it has neither.
    fn render_space_icon(space: &Space, bright: bool) -> AnyElement {
        let color = if bright {
            rgb(space.theme.accent())
        } else {
            rgba(colors().text_faint)
        };
        // An uploaded logo keeps its light and dark parts, in greys unless
        // asked for in color: drawn as one color like the built-in icons,
        // its details would merge.
        if let Some((name, in_color)) = custom_icon(&space.icon) {
            return gpui::img(SharedString::from(format!(
                "{}/{name}",
                crate::assets::SPACE_ICON_DIR
            )))
            .size(px(16.))
            .flex_shrink_0()
            .grayscale(!in_color)
            .opacity(if bright { 1. } else { 0.5 })
            .into_any_element();
        }
        // Filled in, as Arc's are: in outline a space's icon reads as an
        // empty frame beside the tabs' own icons.
        if is_symbol(&space.icon) {
            return icon(&filled_symbol(&space.icon), color).into_any_element();
        }
        if space.icon.is_empty() {
            let dot = color;
            return div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(16.))
                .child(div().size(px(7.)).rounded_full().bg(dot))
                .into_any_element();
        }
        div()
            .flex()
            .flex_shrink_0()
            .justify_center()
            .w(px(16.))
            .text_size(px(13.))
            .opacity(if bright { 1. } else { 0.5 })
            .child(SharedString::from(space.icon.clone()))
            .into_any_element()
    }

    /// The line between pinned tabs and Today, with Arc's button that clears
    /// Today.
    fn render_today_divider(&self, can_clear: bool, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(22.))
            .px_2()
            .child(div().flex_1().h(px(1.)).bg(rgba(colors().stroke)))
            .when(can_clear, |row| {
                row.child(
                    div()
                        .id("clear-today")
                        .role(Role::Button)
                        .aria_label("Clear Today's Tabs")
                        .text_xs()
                        .text_color(rgba(colors().text_faint))
                        .cursor_pointer()
                        .hover(|style| style.text_color(rgba(colors().text_dim)))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.clear_unpinned(window, cx)),
                        )
                        .child("↓ Clear"),
                )
            })
    }

    /// The bottom of the sidebar: one icon per space and a button to add one.
    /// Dropping a tab on a space's icon moves the tab there. Over a windowed
    /// page, which toasts cannot float on, toasts show here for a moment.
    fn render_space_switcher(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(toast) = self.toast.clone().filter(|_| self.page_is_windowed(cx)) {
            return div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .h(px(30.))
                .px_2()
                .text_xs()
                .text_color(rgba(colors().text))
                .child(toast)
                .into_any_element();
        }
        let spaces = self.spaces.iter().enumerate().map(|(index, space)| {
            let selected = index == self.current;
            div()
                    .id(ElementId::NamedInteger("space".into(), index as u64))
                    .role(Role::Tab)
                    .aria_label(if space.name.is_empty() {
                        SharedString::from(format!("Space {}", index + 1))
                    } else {
                        SharedString::from(space.name.clone())
                    })
                    .aria_selected(selected)
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.space_tip = None;
                        this.space_tip_wait = hovered.then(|| {
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(SPACE_TIP_WAIT).await;
                                this.update(cx, |this, cx| {
                                    this.space_tip = Some(index);
                                    cx.notify();
                                })
                                .ok();
                            })
                        });
                        cx.notify();
                    }))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(SPACE_ICON))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgba(colors().glass_hover)))
                    .drag_over::<DraggedTab>(|style, _, _, _| style.bg(rgba(colors().glass_active)))
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                        this.end_tab_drag(cx);
                        this.move_tab_to_space(dragged.id, index, window, cx);
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        log::debug!(target: "input", "space icon {index} clicked");
                        this.enter_space(index, None, window, cx)
                    }))
                    .on_mouse_down(MouseButton::Left, move |event, _, _| {
                        log::debug!(target: "input", "space icon {index} down {:?}", event.position)
                    })
                    .on_mouse_up(MouseButton::Left, move |event, _, _| {
                        log::debug!(target: "input", "space icon {index} up {:?}", event.position)
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.space_menu = Some(index);
                            cx.notify();
                        }),
                    )
                    .when(self.space_menu == Some(index), |this| {
                        this.bg(rgba(colors().glass_active))
                    })
                    .child(Self::render_space_icon(space, selected))
        });
        // The spaces are centered in the sidebar, as in Arc, with room kept
        // on both sides for the add button at the right edge.
        div()
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(30.))
            .child(
                div()
                    .id("spaces")
                    .role(Role::TabList)
                    .aria_label("Spaces")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .justify_center()
                    .px(px(30.))
                    .gap(px(SPACE_ICON_GAP))
                    .children(spaces),
            )
            .child(
                div().absolute().right_0().child(
                    self.icon_button("new-space", "plus", true, cx, |this, window, cx| {
                        this.new_space(window, cx)
                    })
                    .aria_label("New Space"),
                ),
            )
            .children(
                self.space_menu
                    .map(|index| self.render_space_menu(index, cx)),
            )
            .children(
                self.space_tip
                    .filter(|_| self.space_menu.is_none() && !cx.has_active_drag())
                    .and_then(|index| self.render_space_tip(index)),
            )
            .into_any_element()
    }

    /// A space's name, centered above its icon in the switcher.
    fn render_space_tip(&self, index: usize) -> Option<Div> {
        let space = self.spaces.get(index)?;
        // The icons sit side by side around the middle of the row.
        let count = self.spaces.len() as f32;
        let row = count * SPACE_ICON + (count - 1.) * SPACE_ICON_GAP;
        let center = index as f32 * (SPACE_ICON + SPACE_ICON_GAP) + SPACE_ICON / 2.;
        Some(
            div()
                .absolute()
                .bottom(px(32.))
                .left_0()
                .w_full()
                .flex()
                .justify_center()
                .child(
                    floating_glass()
                        .relative()
                        .left(px(center - row / 2.))
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .rounded(px(7.))
                        .text_xs()
                        .text_color(rgba(colors().text))
                        .child(SharedString::from(space.name.clone())),
                ),
        )
    }

    /// What a right-click on a space's icon offers, just above the switcher.
    fn render_space_menu(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let space = &self.spaces[index.min(self.spaces.len() - 1)];
        let can_delete = self.spaces.len() > 1;
        div()
            .absolute()
            .bottom(px(34.))
            .left_0()
            .w_full()
            .flex()
            .justify_center()
            .child(
                menu_surface()
                    .id("space-menu")
                    .role(Role::Menu)
                    .aria_label(SharedString::from(space.name.clone()))
                    .occlude()
                    .w(px(190.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.space_menu = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(px(28.))
                            .px_2()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgba(colors().text_faint))
                            .child(Self::render_space_icon(space, true))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(space.name.clone())),
                            ),
                    )
                    .child(
                        menu_item("space-menu-edit", "pencil", "Edit Space…", false).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.space_menu = None;
                                this.enter_space(index, None, window, cx);
                                this.open_space_editor(window, cx);
                            }),
                        ),
                    )
                    .child(
                        menu_item("space-menu-folder", "folder", "New folder", false).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.space_menu = None;
                                this.enter_space(index, None, window, cx);
                                this.new_folder(None, window, cx);
                            }),
                        ),
                    )
                    .when(space.pinned_count() > 0, |menu| {
                        let label = if space.pins_collapsed {
                            "Show Pinned Tabs"
                        } else {
                            "Hide Pinned Tabs"
                        };
                        menu.child(menu_item("space-menu-pins", "pin", label, false).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.space_menu = None;
                                this.enter_space(index, None, window, cx);
                                this.toggle_pins_collapsed(cx);
                            }),
                        ))
                    })
                    .when(can_delete, |menu| {
                        menu.child(menu_separator()).child(
                            menu_item("space-menu-delete", "trash", "Delete Space…", true)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_delete_space(index, window, cx)
                                })),
                        )
                    }),
            )
    }

    /// Where you are, as Arc shows it: just the host of a web page, without
    /// `www.`. Other addresses (files, extension pages) show in full, the
    /// host bright and the rest dimmed. Truncates at the start, so the end
    /// of a host, which says whose site it is, always shows; the command bar
    /// has the whole URL.
    fn render_url(url: &str) -> impl IntoElement {
        // `accounts.google.com.security-check.evil.tld` must not be cut down
        // to what it is pretending to be.
        let text = div()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis_start()
            .text_size(px(14.));
        if url.is_empty() {
            return text
                .text_color(rgba(colors().text_faint))
                .child("Search or Enter URL...");
        }
        let scheme = url
            .split_once(':')
            .map(|(scheme, _)| scheme.to_ascii_lowercase());
        if matches!(scheme.as_deref(), Some("http" | "https")) {
            let host = display_host(url);
            if !host.is_empty() {
                // The names before the site itself are dimmer than it.
                let names = HighlightStyle {
                    color: Some(rgba(colors().text_dim).into()),
                    ..Default::default()
                };
                let site = site_start(&host);
                return text
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgba(colors().text))
                    .child(
                        StyledText::new(SharedString::from(host))
                            .with_highlights((site > 0).then_some((0..site, names))),
                    );
            }
        }
        let host = HighlightStyle {
            color: Some(rgba(colors().text).into()),
            ..Default::default()
        };
        text.text_color(rgba(colors().text_dim)).child(
            StyledText::new(SharedString::from(url.to_string()))
                .with_highlights(host_range(url).map(|range| (range, host))),
        )
    }

    /// The page, as a rounded card that floats on the glass.
    fn render_page(
        &self,
        webview: Entity<Webview>,
        radius: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // The loading sweep is drawn over the page, so a windowed page (a
        // native view on top of gpui) would hide it.
        let is_loading = webview.read(cx).is_loading() && !webview.read(cx).is_windowed();

        // An agent's page has the agent's cursor on top.
        let cursor = self.render_agent_cursor();
        let guard = self.render_agent_guard(cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .rounded(px(radius))
            .overflow_hidden()
            // Not a card when it is all of the window, as on a first run:
            // its shadow would fall on the strip above it.
            .when(!self.onboarding, |page| page.shadow(page_card_shadow()))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(div().size_full().child(webview))
                    // While the agent has the window, the page takes
                    // nothing from the person.
                    .children(guard)
                    .children(cursor),
            )
            // A sliver of light that sweeps across the top while a page loads.
            // gpui draws it over the page, which a native child view could not do.
            .when(is_loading, |this| {
                this.child(
                    div().absolute().top_0().left_0().w_full().h(px(2.)).child(
                        div()
                            .absolute()
                            .top_0()
                            .h_full()
                            .w(relative(0.3))
                            .rounded_full()
                            .bg(linear_gradient(
                                90.,
                                linear_color_stop(rgba(colors().accent & 0xffffff00), 0.),
                                linear_color_stop(rgba(colors().accent), 1.),
                            ))
                            .with_animation(
                                "loading",
                                Animation::new(Duration::from_millis(1100))
                                    .repeat()
                                    .with_easing(gpui::ease_in_out),
                                |bar, delta| bar.left(relative(-0.3 + delta * 1.3)),
                            ),
                    ),
                )
            })
    }

    /// What the page area shows when no tab is open.
    fn render_empty_state() -> impl IntoElement {
        let hint = |keys: &'static str, label: &'static str| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_6()
                .w(px(220.))
                .text_sm()
                .text_color(rgba(colors().text_dim))
                .child(label)
                .child(key_hint(keys))
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .rounded(px(12.))
            .border_1()
            .border_color(rgba(colors().stroke))
            .child(hint("⌘T", "New tab"))
            .child(hint("⌘⇧T", "Reopen closed tab"))
            .child(hint("⌘1–9", "Switch to tab"))
            .child(hint("⌘S", "Toggle sidebar"))
    }

    /// Whether the active page is a native view, which gpui cannot draw over.
    /// Overlays then sit beside the page instead of on it.
    fn page_is_windowed(&self, cx: &App) -> bool {
        self.active_webview()
            .is_some_and(|webview| webview.read(cx).is_windowed())
    }

    /// Floats over the page's top right corner, or, over a windowed page,
    /// sits above it as a strip the way Chrome's does.
    fn render_find_bar(&self, floating: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let find = self.find.as_ref().expect("only rendered while finding");

        floating_glass()
            .id("find-bar")
            .role(Role::SearchInput)
            .aria_label("Find in page")
            .aria_value(SharedString::from(find.text.clone()))
            .track_focus(&self.find_focus)
            .on_key_down(cx.listener(Self::on_find_key))
            .when(floating, |bar| {
                bar.absolute().top(px(12.)).right(px(16.)).w(px(320.))
            })
            .when(!floating, |bar| bar.w_full().flex_shrink_0().mb(px(8.)))
            .h(px(40.))
            .pl_3()
            .pr_1()
            .rounded(px(12.))
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .child(icon("search", rgba(colors().text_dim)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Self::render_field_text(find, "Find in page")),
            )
            .children(self.render_find_count(cx))
            .child(
                self.icon_button(
                    "find-previous",
                    "arrow-left",
                    !find.text.is_empty(),
                    cx,
                    |this, _, cx| this.find_step(false, cx),
                )
                .aria_label("Previous Match"),
            )
            .child(
                self.icon_button(
                    "find-next",
                    "arrow-right",
                    !find.text.is_empty(),
                    cx,
                    |this, _, cx| this.find_step(true, cx),
                )
                .aria_label("Next Match"),
            )
            .child(
                self.icon_button("find-close", "x", true, cx, |this, window, cx| {
                    this.close_find(window, cx)
                })
                .aria_label("Close Find"),
            )
    }

    fn render_toast(&self, text: SharedString) -> impl IntoElement {
        div()
            .absolute()
            .bottom(px(20.))
            .left_0()
            .w_full()
            .flex()
            .justify_center()
            .child(
                floating_glass()
                    .px_4()
                    .py_2()
                    .rounded_full()
                    .text_sm()
                    .text_color(rgba(colors().text))
                    .child(text)
                    .with_animation(
                        ElementId::NamedInteger("toast".into(), self.toast_generation),
                        Animation::new(Duration::from_millis(220))
                            .with_easing(gpui::ease_out_quint()),
                        |toast, delta| toast.opacity(delta).mt(px(8. * (1. - delta))),
                    ),
            )
    }
}

impl Focusable for BrowserWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Nothing to draw, and no spaces to draw it from: see `waiting`.
        if self.opening {
            return div().size_full().into_any_element();
        }
        self.render_open(window, cx).into_any_element()
    }
}

impl BrowserWindow {
    fn render_open(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // `shown` runs from 0 (sidebar hidden) to 1 (sidebar out). While it is
        // between, redraw every frame until the slide settles.
        let (shown, revealing) = self.sidebar_progress();
        let (docked, docking) = self.dock_progress();
        let sliding = revealing || docking;
        let onboarding = self.onboarding;
        // A call left in another tab pops out into a window of its own.
        self.sync_call_window(window, cx);
        self.sync_page_fullscreen(window, cx);
        self.sync_split(window, cx);
        self.sync_link_drop(window, cx);
        self.sync_window_title(window, cx);
        // The store's button wears the theme of its tab's space, as it is now.
        self.sync_store_buttons(cx);
        self.sync_install_prompt(window, cx);
        self.reload_moved_tab(window, cx);
        if !docking {
            self.dock_slide = None;
        }
        if sliding {
            log::trace!(target: "perf", "slide frame {shown:.3}");
            window.request_animation_frame();
            // Hold the page at its size with the sidebar hidden, the largest
            // it gets: the whole window.
            if self.held_page.is_none() {
                if let Some(webview) = self.active_webview().filter(|w| w.read(cx).is_windowed()) {
                    webview.read(cx).hold_size(Some(window.viewport_size()));
                    self.held_page = Some(webview);
                }
            }
        } else {
            self.sidebar_slide = None;
            if let Some(webview) = self.held_page.take() {
                webview.read(cx).hold_size(None);
            }
        }
        // A space switch, or a swipe springing back, redraws every frame
        // until it settles.
        let switching = self
            .space_switch
            .as_ref()
            .is_some_and(|switch| eased_since(switch.start, SPACE_SWITCH).is_some());
        let releasing = self
            .swipe_release
            .as_ref()
            .is_some_and(|release| eased_since(release.start, SPACE_SWITCH).is_some());
        if switching || releasing {
            window.request_animation_frame();
        }
        if switching || releasing || self.swipe.is_some() {
            perf_frame(if switching { "switch" } else { "swipe" });
        }
        let (tint_top, tint_bottom) = self.tint();
        if !switching {
            self.space_switch = None;
        }
        if !releasing {
            self.swipe_release = None;
        }

        // The sidebar slides out from under the window's left edge: a clipping
        // frame grows to full width while the sidebar inside moves with it.
        // Kept open, the page moves aside for it; peeking, it floats over the
        // page like a sheet.
        let fullscreen = window.is_fullscreen();
        self.visible_sidebar_width = self.sidebar_width.min(Self::sidebar_max_width(window));
        let sidebar_width = self.visible_sidebar_width;
        let windowed = self.page_is_windowed(cx);
        // Peeking, the sidebar is a rounded card floating over the page, inset
        // from the window's edges. As it docks it grows into the plain
        // sidebar, flush with the window.
        let floating = shown > docked + 0.001;
        let float = if floating { 1. - docked } else { 0. };
        let inset = FLOATING_SIDEBAR_INSET * float;
        self.sidebar_inset = inset;
        let radius = FLOATING_SIDEBAR_RADIUS * float;
        let card = Bounds::new(
            point(
                px(inset - (sidebar_width + inset) * (1. - shown)),
                px(inset),
            ),
            size(
                px(sidebar_width),
                window.viewport_size().height - px(2. * inset),
            ),
        );
        let card_bounds = card;
        let sidebar = (shown > 0.001).then(|| {
            div()
                .absolute()
                .left(card.origin.x)
                .top(card.origin.y)
                .w(card.size.width)
                .h(card.size.height)
                .rounded(px(radius))
                .overflow_hidden()
                // Floating over an off-screen page, keep the pointer off the
                // page beneath. Kept open, nothing is beneath, and occluding
                // would hide moves over the sidebar from the root, which
                // drags the sidebar's edge.
                .when(floating, |card| card.occlude())
                // Kept open it fades in and out as it slides; floating, it is
                // solid for most of the way, fading only at the very edge.
                .opacity(if floating {
                    (shown * 3.).min(1.)
                } else {
                    shown
                })
                .when(floating, |card| {
                    card.border_1()
                        .border_color(rgba(colors().stroke))
                        .shadow(floating_card_shadow())
                })
                // Its own background, in the space's color: a windowed page
                // has a hole cut where the card is, and an off-screen one is
                // drawn under the card and needs covering.
                .when(floating, |card| {
                    let alpha = ((1. - FLOATING_SIDEBAR_PAGE_OPACITY) * 255.) as u32;
                    card.bg(linear_gradient(
                        180.,
                        linear_color_stop(rgba(tint_top << 8 | alpha), 0.),
                        linear_color_stop(rgba(tint_bottom << 8 | alpha), 1.),
                    ))
                    // And over that the window's own backdrop where the card
                    // is, so it is a piece of the space as the kept-open
                    // sidebar is: its glow and grain too.
                    .child(space_card_backdrop(
                        &self.space().theme,
                        window.viewport_size(),
                        card_bounds,
                        radius,
                    ))
                })
                .child(self.render_sidebar(
                    if fullscreen {
                        SidebarLayout::Fullscreen
                    } else {
                        SidebarLayout::Window
                    },
                    cx,
                ))
        });
        let page_left = (sidebar_width + PAGE_GAP) * docked;
        let overlay = floating.then_some((card, px(radius), FLOATING_SIDEBAR_PAGE_OPACITY));
        if sliding {
            log::debug!(target: "input", "slide: out {shown:.2}, docked {docked:.2}, floating {floating}, windowed {windowed}");
        }
        // The traffic lights belong to the sidebar's top strip and ride in and
        // out with it, fading as it does, so the page never has to move down
        // to make room for them.
        // An agent's window has no sidebar, and keeps them in its strip.
        let hide_traffic_lights = shown <= 0.001 && !self.is_agent();
        if hide_traffic_lights != self.traffic_lights_hidden {
            self.traffic_lights_hidden = hide_traffic_lights;
            crate::window_chrome::set_traffic_lights_hidden(window, hide_traffic_lights);
            // Shown again, AppKit puts them back where it keeps them by
            // default, so put them back where they belong.
            #[cfg(target_os = "macos")]
            if !hide_traffic_lights {
                let (x, y) = TRAFFIC_LIGHTS_ORIGIN;
                window.set_traffic_light_position(point(px(x), px(y)));
            }
        }
        let lights = (
            f32::from(card.origin.x) - inset,
            if floating {
                (shown * 3.).min(1.)
            } else {
                shown
            },
        );
        if !hide_traffic_lights && self.traffic_lights_at != lights {
            self.traffic_lights_at = lights;
            crate::window_chrome::place_traffic_lights(window, lights.0, lights.1);
        }
        // With the sidebar away the page fills the window edge to edge; its
        // margins and rounded corners come in with the sidebar.
        // An agent's page is a card on the window's glass as a page beside a
        // sidebar is, though it has none.
        let page_radius = match self.is_agent() {
            true => PAGE_RADIUS,
            false => PAGE_RADIUS * docked,
        };
        // What the page or the browser has to say, as cards over the page.
        let notices: Vec<AnyElement> = [
            self.render_fullscreen_notice(),
            self.render_crash_notice(cx),
            self.render_usage_question(cx),
            self.render_move_offer(cx),
            self.render_extension_offer(cx),
            self.render_permission_prompt(cx),
            self.render_password_prompt(cx),
            self.render_app_prompt(cx),
            self.render_page_requests(window, cx),
        ]
        .into_iter()
        .flatten()
        .collect();
        // The side of the page a dragged tab would take lights up, and the
        // cards wait under the page meanwhile: a hole of theirs across its
        // edge would cut into it.
        let drop_spot = self.split_drop_spot(page_radius);
        let notices = if drop_spot.is_some() {
            Vec::new()
        } else {
            notices
        };
        let notice_holes = self.notice_places(notices.len(), window);
        // A round hole in the page under each extension bubble out over it,
        // and one under each card.
        // A sidebar that is only out for the pointer has the page's one
        // big hole to itself, and the others give way to it. While a tab
        // is dragged out of it, it stays out, and what the tab needs over
        // the page has to show too: then its hole is one among the others,
        // each kept clear of it, as two holes cancel where they meet.
        let sidebar_hole = overlay
            .filter(|_| self.dragging_tab.is_some())
            .map(|(card, radius, _)| (card, radius));
        let overlay = overlay.filter(|_| sidebar_hole.is_none());
        let clear_of_sidebar = |(place, radius): (Bounds<Pixels>, Pixels)| match sidebar_hole {
            Some((card, _)) if place.intersects(&card) => {
                let left = card.right();
                (place.right() > left).then(|| {
                    let corner = point(left, place.top());
                    (Bounds::from_corners(corner, place.bottom_right()), radius)
                })
            }
            _ => Some((place, radius)),
        };
        let mut spots = if sidebar_hole.is_some() {
            Vec::new()
        } else {
            self.cluster_spots()
        };
        spots.extend(drop_spot.and_then(clear_of_sidebar));
        // And one under a tab in hand, which is drawn under the page too.
        let in_hand = self.dragged_tab_spot(&spots).and_then(clear_of_sidebar);
        spots.extend(in_hand);
        spots.extend(sidebar_hole);
        spots.extend(notice_holes.iter().map(|hole| (*hole, px(notice::RADIUS))));
        let page = match (self.render_crash_card(cx), self.active_webview()) {
            // The agent may be working out of sight behind a crashed tab.
            (Some(card), _) => self.render_agent_behind(card, page_radius),
            (None, Some(webview)) => {
                webview.read(cx).set_overlay(overlay);
                webview.read(cx).set_overlay_spots(spots.clone());
                if webview.read(cx).corner_radius() != px(page_radius) {
                    webview.update(cx, |webview, cx| {
                        webview.set_corner_radius(px(page_radius));
                        cx.notify();
                    });
                }
                let page = self
                    .render_page(webview, page_radius, cx)
                    .into_any_element();
                // The agent's tab, while it works out of sight, under it.
                let page = self.render_agent_behind(page, page_radius);
                self.render_split(page, page_radius, overlay, spots, window, cx)
            }
            // A first run, before its page is there: the page's own ground.
            (None, None) if onboarding => div()
                .size_full()
                .bg(rgba(crate::style::onboarding_ground()))
                .into_any_element(),
            (None, None) => Self::render_empty_state().into_any_element(),
        };
        let find_bar = self
            .find
            .is_some()
            .then(|| self.render_find_bar(!windowed, cx));
        let (find_strip, find_overlay) = if windowed {
            (find_bar, None)
        } else {
            (None, find_bar)
        };
        // Over a windowed page, toasts show in the sidebar footer instead.
        let toast = self
            .toast
            .clone()
            .filter(|_| !windowed)
            .map(|text| self.render_toast(text));

        div()
            .track_focus(&self.root_focus)
            .key_context("BrowserWindow")
            .relative()
            // Dragging the sidebar's edge. The drag keeps reaching this view
            // even over the page, because AppKit sends a drag to the view the
            // press started in.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    log::debug!(
                        target: "input",
                        "window down {:?}: sidebar kept {}, peeking {}, out {:?}, docked {:?}, inset {}, page windowed {}, window {:?}",
                        event.position,
                        this.show_sidebar,
                        this.peeking,
                        this.sidebar_progress(),
                        this.dock_progress(),
                        this.sidebar_inset,
                        this.page_is_windowed(cx),
                        window.viewport_size(),
                    )
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                |event, _, _| log::debug!(target: "input", "window up {:?}", event.position),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.peek_on_mouse_move(f32::from(event.position.x), window, cx);
                if let Some(grab) = this.sidebar_drag {
                    this.sidebar_width = (f32::from(event.position.x) - grab)
                        .clamp(SIDEBAR_MIN_WIDTH, Self::sidebar_max_width(window));
                    cx.notify();
                }
                this.resize_split_to(event.position.x, cx);
            }))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedTab>, window, cx| {
                    let dragged = event.drag(cx).id;
                    this.drag_tab_at(dragged, event.event.position, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                    this.finish_sidebar_resize(cx);
                    this.finish_split_resize(cx);
                    this.drop_tab_at(event.position, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                    this.finish_sidebar_resize(cx);
                    this.finish_split_resize(cx);
                    this.drop_tab_at(event.position, window, cx);
                }),
            )
            .flex()
            .flex_row()
            .size_full()
            // The space's theme over the system blur, as Arc tints its
            // windows: first, so everything else draws on top of it. It has
            // no mouse handlers, so the pointer goes straight through.
            .child(self.render_backdrop(window))
            .text_color(rgba(colors().text))
            // Before the page in an agent's window hears a key: Esc stops
            // the agent.
            .when(self.is_agent(), |root| {
                root.capture_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.agent_key(event, cx)),
                )
            })
            .on_action(cx.listener(|this, _: &Minimize, window, cx| this.minimize(window, cx)))
            // The browser's commands: none of them until a first run's
            // welcome page is done with.
            .when(!onboarding, |root| {
                root
            // Tabs
            .on_action(
                cx.listener(|this, _: &NewTab, window, cx| this.open_command_bar(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(id) = this.active {
                    match this.is_agent() {
                        true => this.agent_person_closes(id, window, cx),
                        false => this.close_tab(id, window, cx),
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &ReopenClosedTab, window, cx| {
                this.reopen_closed(0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReopenClosed1, w, cx| this.reopen_closed(0, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed2, w, cx| this.reopen_closed(1, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed3, w, cx| this.reopen_closed(2, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed4, w, cx| this.reopen_closed(3, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed5, w, cx| this.reopen_closed(4, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed6, w, cx| this.reopen_closed(5, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed7, w, cx| this.reopen_closed(6, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed8, w, cx| this.reopen_closed(7, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed9, w, cx| this.reopen_closed(8, w, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosed10, w, cx| this.reopen_closed(9, w, cx)))
            .on_action(cx.listener(|this, _: &TogglePin, _, cx| {
                if let Some(id) = this.active {
                    this.toggle_pin(id, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ClearUnpinnedTabs, window, cx| {
                this.clear_unpinned(window, cx)
            }))
            .on_action(cx.listener(|this, _: &DuplicateTab, window, cx| {
                if let Some(id) = this.active {
                    this.duplicate_tab(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &MuteAllTabs, _, cx| this.set_all_muted(true, cx)))
            .on_action(cx.listener(|this, _: &UnmuteAllTabs, _, cx| this.set_all_muted(false, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle_tabs(1, window, cx)))
            .on_action(
                cx.listener(|this, _: &PreviousTab, window, cx| this.cycle_tabs(-1, window, cx)),
            )
            .on_action(cx.listener(|this, _: &RecentTab, window, cx| {
                // In an agent's window, Ctrl-Tab goes along its row.
                if this.is_agent() {
                    this.agent_cycle(1, window, cx);
                    return;
                }
                // The tab used before this one, in this space.
                let previous = this
                    .recent
                    .iter()
                    .copied()
                    .find(|id| Some(*id) != this.active && this.in_view(*id));
                if let Some(id) = previous {
                    this.activate(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ActivateTab1, w, cx| this.activate_index(0, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab2, w, cx| this.activate_index(1, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab3, w, cx| this.activate_index(2, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab4, w, cx| this.activate_index(3, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab5, w, cx| this.activate_index(4, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab6, w, cx| this.activate_index(5, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab7, w, cx| this.activate_index(6, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateTab8, w, cx| this.activate_index(7, w, cx)))
            .on_action(cx.listener(|this, _: &ActivateLastTab, w, cx| {
                if this.is_agent() {
                    this.agent_key_tab(0, true, w, cx);
                    return;
                }
                let last = this.tabs().len().saturating_sub(1);
                this.activate_index(last, w, cx)
            }))
            // Spaces
            .on_action(cx.listener(|this, _: &NewSpace, w, cx| this.new_space(w, cx)))
            .on_action(cx.listener(|this, _: &EditSpace, w, cx| this.open_space_editor(w, cx)))
            .on_action(cx.listener(|this, _: &DeleteSpace, w, cx| {
                this.confirm_delete_space(this.current, w, cx)
            }))
            .on_action(cx.listener(|this, _: &NextSpace, w, cx| this.step_space(1, w, cx)))
            .on_action(cx.listener(|this, _: &PreviousSpace, w, cx| this.step_space(-1, w, cx)))
            .on_action(
                cx.listener(|this, _: &ActivateSpace1, w, cx| this.enter_space(0, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace2, w, cx| this.enter_space(1, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace3, w, cx| this.enter_space(2, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace4, w, cx| this.enter_space(3, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace5, w, cx| this.enter_space(4, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace6, w, cx| this.enter_space(5, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace7, w, cx| this.enter_space(6, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace8, w, cx| this.enter_space(7, None, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ActivateSpace9, w, cx| this.enter_space(8, None, w, cx)),
            )
            .on_action(cx.listener(|this, _: &CopyUrl, _, cx| this.copy_url(false, cx)))
            .on_action(cx.listener(|this, _: &CopyUrlAsMarkdown, _, cx| this.copy_url(true, cx)))
            .on_action(
                cx.listener(|this, _: &PasteAndGo, window, cx| this.paste_and_go(window, cx)),
            )
            // Page
            .on_action(cx.listener(|this, _: &FocusAddressBar, window, cx| {
                this.open_command_bar(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &Back, _, cx| this.navigate_page(cx, |page| page.go_back())),
            )
            .on_action(cx.listener(|this, _: &Forward, _, cx| {
                this.navigate_page(cx, |page| page.go_forward())
            }))
            .on_action(
                cx.listener(|this, _: &Reload, _, cx| this.navigate_page(cx, |page| page.reload())),
            )
            .on_action(cx.listener(|this, _: &HardReload, _, cx| {
                this.navigate_page(cx, |page| page.reload_ignoring_cache())
            }))
            .on_action(
                cx.listener(|this, _: &ZoomIn, _, cx| {
                    this.with_page(cx, |page| page.zoom(Zoom::In))
                }),
            )
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.with_page(cx, |page| page.zoom(Zoom::Out))
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.with_page(cx, |page| page.zoom(Zoom::Reset))
            }))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(window, cx)))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.find_step(true, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.find_step(false, cx)))
            .on_action(cx.listener(|this, _: &DevTools, _, cx| {
                this.with_page(cx, |page| page.show_dev_tools())
            }))
            // Editing
            .on_action(cx.listener(|this, _: &Undo, w, cx| this.undo(w, cx)))
            .on_action(cx.listener(|this, _: &Redo, w, cx| this.edit(EditCommand::Redo, w, cx)))
            .on_action(cx.listener(|this, _: &Cut, w, cx| this.edit(EditCommand::Cut, w, cx)))
            .on_action(cx.listener(|this, _: &Copy, w, cx| this.edit(EditCommand::Copy, w, cx)))
            .on_action(cx.listener(|this, _: &Paste, w, cx| this.edit(EditCommand::Paste, w, cx)))
            .on_action(
                cx.listener(|this, _: &SelectAll, w, cx| this.edit(EditCommand::SelectAll, w, cx)),
            )
            // Window
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &ToggleSplitView, w, cx| this.toggle_split(w, cx)))
            .on_action(
                cx.listener(|this, _: &ToggleLittleLinks, _, cx| this.toggle_little_links(cx)),
            )
            .on_action(
                cx.listener(|this, _: &InstallUblockLite, _, cx| this.install_ublock_lite(cx)),
            )
            .map(|root| Self::on_chrome_actions(root, cx))
            .map(|root| Self::on_page_actions(root, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .p(px(PAGE_MARGIN * docked))
                    // Next to the sidebar the gap to it is narrower than the
                    // margin the page keeps from the window's edge.
                    .pl(px(page_left))
                    // An agent's window: the margin all round, with its
                    // strip in place of the one above.
                    .when(self.is_agent(), |area| area.p(px(PAGE_MARGIN)).pt_0())
                    // A first run's page has the whole window but a strip
                    // above it, in its own color, to drag the window by.
                    .when(onboarding, |area| {
                        area.pt(px(crate::style::ONBOARDING_STRIP)).child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .w_full()
                                .h(px(crate::style::ONBOARDING_STRIP))
                                .bg(rgba(crate::style::onboarding_ground()))
                                .on_mouse_down(MouseButton::Left, window_drag_handle),
                        )
                    })
                    // The margin above the page drags the window, as a
                    // titlebar would.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w_full()
                            .h(px(PAGE_MARGIN * docked))
                            .on_mouse_down(MouseButton::Left, window_drag_handle),
                    )
                    // An agent's window: its strip, whether or not a page
                    // is under it.
                    .children(self.render_agent_strip(cx))
                    .children(self.render_agent_tabs(cx))
                    .children(find_strip)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(page)
                                    .children(find_overlay)
                                    .children(toast)
                                    .children(self.render_notices(
                                        notices,
                                        &notice_holes,
                                        window,
                                    )),
                            )
                            // Beside an agent's page: the log of what it
                            // has asked for.
                            .children(self.render_agent_console()),
                    )
                    // A question the agent has for the person: over the
                    // page, or over where one would be, since the agent may
                    // ask before it has opened anything.
                    .children(self.render_agent_question(cx)
                    ),
            )
            .children(self.render_extension_panel(window, cx))
            // After the page, so it is on top of it while floating.
            .children(sidebar)
            // What the hole for a tab in hand shows around the tab: its own
            // color, not the dark under the page. The tab is drawn where
            // the pointer is now and the hole where it was a frame ago.
            .children(in_hand.map(|(place, radius)| {
                // Only where the hole is: over the sidebar it would trail
                // the tab for all to see.
                let place = place.intersect(&self.page_area());
                div()
                    .absolute()
                    .left(place.origin.x)
                    .top(place.origin.y)
                    .w(place.size.width)
                    .h(place.size.height)
                    .rounded(radius)
                    .bg(rgba(self.space().theme.tint().0 << 8 | 0xff))
            }))
            .children((docked >= 1.).then(|| self.render_sidebar_resize_handle(cx)))
    }
}

/// Copies an SVG into the space icons folder, named by a hash of it, and
/// says the name.
fn save_space_icon(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest as _, Sha256};
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_SPACE_ICON {
        return Err("it is bigger than 512 KB".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "it is not an SVG".to_string())?;
    if !text.contains("<svg") {
        return Err("it is not an SVG".into());
    }
    let digest = Sha256::digest(&bytes);
    let hex: String = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{hex}.svg");
    let dir = crate::prefs::profile_dir()
        .ok_or("no home folder")?
        .join(crate::assets::SPACE_ICON_DIR);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    crate::prefs::write_atomic(&dir.join(&name), &bytes).map_err(|error| error.to_string())?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_space_icon_has_its_filled_art() {
        use gpui::AssetSource;
        for symbol in SPACE_SYMBOLS {
            let path = format!("icons/{}.svg", filled_symbol(symbol));
            assert!(path.ends_with("-filled.svg"), "{path}");
            let art = crate::assets::Assets.load(&path).unwrap();
            assert!(art.is_some_and(|art| art.starts_with(b"<svg")), "{path}");
        }
        // One that is not a space's own is left as it is.
        assert_eq!(filled_symbol("puzzle"), "puzzle");
    }

    #[test]
    fn reloads_arrow_goes_out_fast_and_comes_all_the_way_back() {
        assert!(nudge(0.).abs() < 1e-5 && nudge(1.).abs() < 1e-5);
        // All the way out a third of the way through, and never past it.
        assert!((nudge(0.32) - 1.).abs() < 1e-3);
        let steps: Vec<f32> = (0..=50).map(|step| nudge(step as f32 / 50.)).collect();
        assert!(steps.iter().all(|turned| (0. ..=1.).contains(turned)));
        // Further out a tenth of the way in than a tenth from the end.
        assert!(nudge(0.1) > nudge(0.9));
    }

    #[test]
    fn an_uploaded_icon_says_whether_it_keeps_its_colors() {
        assert_eq!(custom_icon("svg:0a1b.svg"), Some(("0a1b.svg", false)));
        assert_eq!(custom_icon("svg-color:0a1b.svg"), Some(("0a1b.svg", true)));
        assert_eq!(custom_icon("svg:../x.svg"), None);
        assert_eq!(custom_icon("home"), None);
        assert!(!is_symbol("svg-color:0a1b.svg"));
    }
}
