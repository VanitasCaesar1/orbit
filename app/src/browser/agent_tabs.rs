//! The tabs of an agent's window: a row of them under its strip, once it has
//! more than one, and which of them the window shows.
//!
//! The window follows the agent: whatever tab it opens or acts on is the one
//! that shows. The person may look at another, by clicking it in the row or
//! with Cmd-1 to 9, and the window then stays on that one while the agent
//! goes on in its own tab, out of sight, until they press Follow. They can
//! close a tab, with its × or Cmd-W, but not open one, nor bring a closed
//! one back: the tabs are the agent's.
//!
//! A tab the agent works in out of sight is still laid out and drawn, under
//! the one showing, so its page keeps its size and paints as it would if it
//! showed: snapshots, clicks and pictures of it are as they would be. So is
//! every tab one of its calls still works in, until it has no call left on
//! the way, since calls can run side by side in different tabs.
//!
//! The row is one row for the whole window, whichever spaces its tabs are
//! in: the Agents space, signed in nowhere, and any of the person's spaces
//! the agent was let into. A tab in one of the person's spaces carries that
//! space's icon. Showing such a tab takes the window into its space, as a
//! tab in another space does in the person's own windows; the agent was
//! let in already, so nothing is asked.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use gpui::{
    div, prelude::*, px, rgba, Animation, AnimationExt, AnyElement, Context, Entity, ImageSource,
    MouseButton, RenderImage, SharedString, Window,
};
use gpui_cef::Webview;

use super::BrowserWindow;
use crate::style::{colors, glass, icon};

/// How tall the row is, and the gap under it to the page.
const ROW: f32 = 30.;
const ROW_GAP: f32 = 6.;
/// How wide a tab grows, when there is room.
const TAB_WIDE: f32 = 200.;
/// How long a tab takes to open out or close up, and the row to slide.
const SLIDE: Duration = Duration::from_millis(220);

/// Which of an agent's tabs its window shows: the one it is at, or one the
/// person chose to look at instead.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Watch {
    /// The tab the agent opened or acted on last: what its calls that name
    /// no tab act on.
    current: Option<u64>,
    /// A tab the person is looking at instead, which the window stays on.
    held: Option<u64>,
    /// Counts the person's choices, so the Follow pill comes in each time.
    holds: u64,
    /// The agent's tab that closed while it was current, until it acts on
    /// another: its calls that name no tab are told so, rather than going
    /// to some other tab.
    lost: Option<u64>,
}

impl Watch {
    pub(super) fn current(&self) -> Option<u64> {
        self.current
    }

    /// Whether the window goes where the agent goes.
    pub(super) fn follows(&self) -> bool {
        self.held.is_none()
    }

    /// The agent acts on `tab`. Says whether the window shows it: when it
    /// follows the agent, or the person was looking at that tab anyway, in
    /// which case it follows again.
    pub(super) fn agent_acts(&mut self, tab: u64) -> bool {
        self.current = Some(tab);
        self.lost = None;
        if self.held == Some(tab) {
            self.held = None;
        }
        self.follows()
    }

    /// The person chose `tab`. The agent's own tab is following again; any
    /// other is held.
    pub(super) fn person_shows(&mut self, tab: u64) {
        match self.current == Some(tab) {
            true => self.held = None,
            false => {
                if self.held != Some(tab) {
                    self.holds += 1;
                }
                self.held = Some(tab);
            }
        }
    }

    /// Follow: the window goes back to the agent's tab, which it says.
    pub(super) fn follow(&mut self) -> Option<u64> {
        self.held = None;
        self.current
    }

    /// A tab closed, by anyone.
    pub(super) fn closed(&mut self, tab: u64) {
        if self.held == Some(tab) {
            self.held = None;
        }
        if self.current == Some(tab) {
            self.current = None;
            self.lost = Some(tab);
        }
    }

    /// The agent's current tab that closed, if it has not gone on since.
    pub(super) fn lost(&self) -> Option<u64> {
        self.lost
    }
}

/// What Cmd-1 to 8 or Cmd-9 picks out of `count` tabs: the nth, or with
/// Cmd-9 the last.
pub(super) fn tab_for_key(index: usize, last: bool, count: usize) -> Option<usize> {
    match (last, count) {
        (_, 0) => None,
        (true, _) => Some(count - 1),
        (false, _) => (index < count).then_some(index),
    }
}

/// The agent's tabs, out of the tabs of each space of its window (by index),
/// in the order they were opened: tab ids count up as tabs are made.
pub(super) fn row_order<'a, T>(
    spaces: impl IntoIterator<Item = (usize, &'a [T])>,
    id: impl Fn(&T) -> u64,
) -> Vec<(usize, &'a T)>
where
    T: 'a,
{
    let mut row: Vec<(usize, &T)> = spaces
        .into_iter()
        .flat_map(|(space, tabs)| tabs.iter().map(move |tab| (space, tab)))
        .collect();
    row.sort_by_key(|(_, tab)| id(tab));
    row
}

/// Where in the row a tab that just went was: after every tab left that
/// was opened before it.
pub(super) fn gone_at(left: impl IntoIterator<Item = u64>, gone: u64) -> usize {
    left.into_iter().filter(|id| *id < gone).count()
}

/// The tab `step` along from the one at `shown`, round and round.
pub(super) fn tab_along(shown: Option<usize>, step: isize, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let from = match shown {
        Some(at) => at as isize,
        None if step > 0 => -1,
        None => 0,
    };
    Some((from + step).rem_euclid(count as isize) as usize)
}

/// A tab just closed, closing up in the row where it was.
pub(super) struct Gone {
    id: u64,
    at: usize,
    title: SharedString,
    favicon: Option<Arc<RenderImage>>,
    icon: &'static str,
}

/// Who closed one of the agent's tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Closer {
    /// The page in it, as a sign-in or payment window does when it is
    /// done, or Orbit for it.
    #[default]
    Page,
    /// The person, with its × or Cmd-W.
    Person,
    /// The agent, or Orbit on its behalf, as when a space closes to it.
    Agent,
}

/// What the agent's window keeps of its tabs, in `AgentMark`.
#[derive(Default)]
pub(super) struct AgentTabs {
    pub(super) watch: Watch,
    /// The person's space, by id, that the agent last went into with
    /// `switch_space`, where the tabs it opens from then on go: `None` for
    /// the Agents space. The window shows whichever space the tab showing
    /// is in, which is not always this one.
    pub(super) home: Option<u64>,
    /// Who closed each tab that closed, so a call naming one is told so.
    closed_by: HashMap<u64, Closer>,
    /// Who is closing tabs now: the page itself unless the person or the
    /// agent is (see [`BrowserWindow::agent_closing`]).
    closing: Closer,
    /// Tabs the person asked to close whose page may still be closing, as
    /// a loaded page does, gracefully, a moment later.
    person_closing: BTreeSet<u64>,
    /// Tabs the agent acted on out of sight since it last had no call on
    /// the way: each is drawn under the page showing, since a call may
    /// still be working in it.
    drawn: BTreeSet<u64>,
    /// Whether the row shows, and how many times that changed, so each
    /// slide is an animation of its own.
    row_shows: bool,
    row_slides: u64,
    gone: Vec<Gone>,
}

impl BrowserWindow {
    fn agent_tabs_mut(&mut self) -> Option<&mut AgentTabs> {
        self.links.agent.as_mut().map(|agent| &mut agent.tabs)
    }

    fn agent_watch(&self) -> Watch {
        self.links
            .agent
            .as_ref()
            .map(|agent| agent.tabs.watch)
            .unwrap_or_default()
    }

    /// The agent's tab: the one it opened or acted on last, if it is still
    /// there.
    pub(super) fn agent_current(&self) -> Option<u64> {
        let current = self.agent_watch().current()?;
        self.agent_has(current).then_some(current)
    }

    /// Whether `tab` is one of the agent's, in any space of its window.
    pub(super) fn agent_has(&self, tab: u64) -> bool {
        self.find_tab(tab).is_some()
    }

    /// The row: every tab of the window, whichever space it is in, in the
    /// order the agent opened them, each with the index of its space.
    pub(super) fn agent_row(&self) -> Vec<(usize, &super::Tab)> {
        row_order(
            self.spaces
                .iter()
                .enumerate()
                .map(|(index, space)| (index, space.tabs.as_slice())),
            |tab| tab.id,
        )
    }

    /// The ids along the row.
    fn agent_row_ids(&self) -> Vec<u64> {
        self.agent_row()
            .into_iter()
            .map(|(_, tab)| tab.id)
            .collect()
    }

    /// The index of the space the agent's new tabs go in: the one it last
    /// went into, or the Agents space.
    pub(super) fn agent_home(&self) -> usize {
        let home = self.links.agent.as_ref().and_then(|agent| agent.tabs.home);
        home.and_then(|id| self.spaces.iter().position(|space| space.id == id))
            .unwrap_or(0)
    }

    /// Whether the person holds a tab of their choosing, so the window does
    /// not follow the agent.
    pub(super) fn agent_held(&self) -> bool {
        self.links.agent.is_some() && !self.agent_watch().follows()
    }

    /// Who closed `tab`, if it was one of the agent's and closed.
    pub(crate) fn agent_tab_closed_by(&self, tab: u64) -> Option<Closer> {
        let agent = self.links.agent.as_ref()?;
        agent.tabs.closed_by.get(&tab).copied()
    }

    /// The agent's current tab that closed, if it has not acted on another
    /// since.
    pub(crate) fn agent_lost_tab(&self) -> Option<u64> {
        self.agent_watch().lost()
    }

    /// Whether the agent is working in `tab`: its current tab, or one drawn
    /// out of sight for a call still on the way. Such a tab is in use, and
    /// is not put to sleep.
    pub(super) fn agent_works_in(&self, tab: u64) -> bool {
        self.links.agent.as_ref().is_some_and(|agent| {
            agent.tabs.watch.current() == Some(tab) || agent.tabs.drawn.contains(&tab)
        })
    }

    /// The agent has no call on the way: the tabs it worked in out of sight
    /// are no longer drawn, but for its current one while the person looks
    /// at another (see [`Self::agent_pages_behind`]).
    pub(crate) fn agent_calls_done(&mut self, cx: &mut Context<Self>) {
        let current = self.agent_current();
        let held = !self.agent_watch().follows();
        let Some(tabs) = self.agent_tabs_mut() else {
            return;
        };
        tabs.drawn.clear();
        // Every page but the one showing and the agent's own behind it, if
        // the person holds another, stops painting: also one drawn behind
        // earlier, for a current tab that has since moved on.
        let pages: Vec<(u64, Entity<Webview>)> = self
            .agent_row()
            .into_iter()
            .filter_map(|(_, tab)| Some((tab.id, tab.webview.clone()?)))
            .collect();
        for (tab, page) in pages {
            let still = self.active == Some(tab) || (held && current == Some(tab));
            if !still {
                page.read(cx).set_hidden(true);
            }
        }
        cx.notify();
    }

    /// The agent is about to act on `tab`, which is in the window. Shows
    /// it if the window follows the agent; otherwise readies its page out
    /// of sight, drawn under the one showing.
    pub(super) fn agent_acts_on(
        &mut self,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Webview>> {
        let shows = self.agent_tabs_mut()?.watch.agent_acts(tab);
        // A tab it was at out of sight before stays drawn until it has no
        // call on the way (`agent_calls_done`): one may still work in it.
        if shows {
            if self.active != Some(tab) || self.page_of(tab).is_none() {
                // A tab in another space is loaded first, once its profile
                // has started, so that it shows as the window gets there
                // rather than once the slide is over.
                let elsewhere = self
                    .find_tab(tab)
                    .is_some_and(|(space, _)| space != self.current);
                if elsewhere
                    && self.page_of(tab).is_none()
                    && self.profile_ready_for(tab, window, cx)
                {
                    self.load_tab(tab, true, window, cx);
                }
                let left = self.active.filter(|left| *left != tab);
                self.activate(tab, window, cx);
                self.agent_keep_drawn(cx);
                self.agent_cursor_goes();
                // Another call may still be working in the tab the window
                // left, since calls run side by side: it stays drawn,
                // behind, until none is on the way.
                if let Some(left) = left.filter(|left| self.agent_has(*left)) {
                    if let Some(page) = self.page_of(left) {
                        page.read(cx).set_hidden(false);
                        if let Some(tabs) = self.agent_tabs_mut() {
                            tabs.drawn.insert(left);
                        }
                    }
                }
            }
        } else {
            // Out of sight, once its profile has started: a page made
            // before that is not in the profile. Until then there is no
            // page, and the call waits for one.
            if self.page_of(tab).is_none() {
                self.load_hidden_when_ready(tab, window, cx);
            }
            let page = self.page_of(tab)?;
            page.read(cx).set_hidden(false);
            if let Some(tabs) = self.agent_tabs_mut() {
                tabs.drawn.insert(tab);
            }
        }
        cx.notify();
        self.page_of(tab)
    }

    /// The person chose a tab, with a click in the row or a shortcut.
    pub(super) fn agent_person_shows(
        &mut self,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tabs) = self.agent_tabs_mut() else {
            return;
        };
        tabs.watch.person_shows(tab);
        let behind = (!tabs.watch.follows())
            .then(|| tabs.watch.current())
            .flatten();
        if let Some(behind) = behind {
            tabs.drawn.insert(behind);
        }
        self.activate(tab, window, cx);
        // The agent goes on in its own tab, out of sight, and so does any
        // other call in a tab drawn behind.
        if let Some(page) = behind.and_then(|behind| self.page_of(behind)) {
            page.read(cx).set_hidden(false);
        }
        self.agent_keep_drawn(cx);
        cx.notify();
    }

    /// Follow: the window goes back to the tab the agent is at.
    fn agent_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tabs) = self.agent_tabs_mut() else {
            return;
        };
        let current = tabs.watch.follow();
        if let Some(tab) = current.filter(|tab| self.agent_has(*tab)) {
            self.activate(tab, window, cx);
        }
        self.agent_keep_drawn(cx);
        cx.notify();
    }

    /// After the window shows another tab, which hides the one it left:
    /// the pages still drawn behind for calls on the way keep painting.
    fn agent_keep_drawn(&mut self, cx: &mut Context<Self>) {
        for page in self.agent_pages_behind() {
            page.read(cx).set_hidden(false);
        }
    }

    /// Hand back: whatever the person was looking at, the window follows
    /// the agent again.
    pub(super) fn agent_follows_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.agent_watch().follows() {
            self.agent_follow(window, cx);
        }
    }

    /// The person closes a tab of the agent's, with its × or Cmd-W.
    pub(super) fn agent_person_closes(
        &mut self,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tabs) = self.agent_tabs_mut() {
            tabs.person_closing.insert(tab);
        }
        self.agent_closing(Closer::Person, |this| this.close_tab(tab, window, cx));
    }

    /// The tab the window shows next, after the one showing closed: the
    /// agent's own, which it follows now, or else the last in the row,
    /// whichever space either is in.
    pub(super) fn agent_shows_next(&self) -> Option<u64> {
        self.agent_current()
            .or_else(|| self.agent_row().last().map(|(_, tab)| tab.id))
    }

    /// Closes tabs on behalf of `by`. Any other close is the page's own.
    pub(super) fn agent_closing(&mut self, by: Closer, work: impl FnOnce(&mut Self)) {
        if let Some(tabs) = self.agent_tabs_mut() {
            tabs.closing = by;
        }
        work(self);
        if let Some(tabs) = self.agent_tabs_mut() {
            tabs.closing = Closer::Page;
        }
    }

    /// A tab was taken out of the window, from whichever space. It closes
    /// up in the row, and nothing shows it any more.
    pub(super) fn agent_tab_gone(&mut self, tab: &super::Tab, cx: &mut Context<Self>) {
        let at = gone_at(self.agent_row_ids(), tab.id);
        let gone = Gone {
            id: tab.id,
            at,
            title: tab.title(cx).into(),
            favicon: tab.favicon.clone(),
            icon: tab.icon,
        };
        let Some(tabs) = self.agent_tabs_mut() else {
            return;
        };
        tabs.watch.closed(gone.id);
        tabs.drawn.remove(&gone.id);
        let by = match (tabs.closing, tabs.person_closing.remove(&gone.id)) {
            (Closer::Agent, _) => Closer::Agent,
            (_, true) => Closer::Person,
            (by, false) => by,
        };
        tabs.closed_by.insert(gone.id, by);
        let id = gone.id;
        tabs.gone.push(gone);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLIDE).await;
            this.update(cx, |this, cx| {
                if let Some(tabs) = this.agent_tabs_mut() {
                    tabs.gone.retain(|gone| gone.id != id);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        self.agent_row_check();
    }

    /// Shows the row once there are two tabs, and hides it at one.
    pub(super) fn agent_row_check(&mut self) {
        let shows = self.agent_row().len() >= 2;
        if let Some(tabs) = self.agent_tabs_mut() {
            if tabs.row_shows != shows {
                tabs.row_shows = shows;
                tabs.row_slides += 1;
            }
        }
    }

    /// Where the agent's new tab goes: at the end of the row, so the row
    /// reads in the order the agent opened them, as Cmd-1 to 9 count.
    pub(super) fn agent_tab_to_end(&mut self, tab: u64) {
        let Some((space, index)) = self.find_tab(tab) else {
            return;
        };
        let tabs = &mut self.spaces[space].tabs;
        let moved = tabs.remove(index);
        tabs.push(moved);
    }

    /// The agent's tabs it works in out of sight: drawn under the page
    /// showing, so they keep painting at the page's size. Its current tab
    /// last, nearest the top.
    pub(super) fn agent_pages_behind(&self) -> Vec<Entity<Webview>> {
        let Some(agent) = self.links.agent.as_ref() else {
            return Vec::new();
        };
        let current = self.agent_current();
        let held = !agent.tabs.watch.follows();
        let mut behind: Vec<u64> = agent
            .tabs
            .drawn
            .iter()
            .copied()
            .filter(|tab| Some(*tab) != current)
            .collect();
        if let Some(current) = current.filter(|_| held) {
            behind.push(current);
        }
        behind
            .into_iter()
            .filter(|tab| self.active != Some(*tab) && self.agent_has(*tab))
            .filter_map(|tab| self.page_of(tab))
            .collect()
    }

    /// The page showing over the agent's out of sight, which takes the
    /// pointer from them.
    pub(super) fn render_agent_behind(&self, page: AnyElement, radius: f32) -> AnyElement {
        let behind = self.agent_pages_behind();
        if behind.is_empty() {
            return page;
        }
        div()
            .relative()
            .size_full()
            .children(behind.into_iter().map(|behind| {
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(radius))
                    .overflow_hidden()
                    .child(behind)
            }))
            .child(div().absolute().inset_0().occlude().child(page))
            .into_any_element()
    }

    /// Cmd-1 to 9 in an agent's window: the person looks at that tab.
    pub(super) fn agent_key_tab(
        &mut self,
        index: usize,
        last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = self.agent_row_ids();
        if let Some(at) = tab_for_key(index, last, row.len()) {
            self.agent_person_shows(row[at], window, cx);
        }
    }

    /// Ctrl-Tab, Cmd-{ and Cmd-}: the next or previous tab in the row.
    pub(super) fn agent_cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.agent_row_ids();
        let shown = self
            .active
            .and_then(|id| row.iter().position(|tab| *tab == id));
        if let Some(at) = tab_along(shown, step, row.len()) {
            self.agent_person_shows(row[at], window, cx);
        }
    }

    /// The row of the agent's tabs, under its strip: each with its icon and
    /// title, the one showing raised, and a dot of the agent's color on the
    /// one it is at. With the person looking at another, a Follow pill
    /// takes the window back to the agent.
    pub(super) fn render_agent_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agent = self.links.agent.as_ref()?;
        let tabs = &agent.tabs;
        let working = self.agent_is_working();
        let current = self.agent_current().filter(|_| working);
        let mut row: Vec<AnyElement> = Vec::new();
        let tabs_along = self.agent_row();
        let count = tabs_along.len();
        for (at, (space, tab)) in tabs_along.into_iter().enumerate() {
            for gone in tabs.gone.iter().filter(|gone| gone.at == at) {
                row.push(Self::render_gone_tab(gone));
            }
            let shown = self.active == Some(tab.id);
            // The Agents space is the first, and signed in nowhere: its
            // tabs carry no mark.
            let space = (space > 0).then(|| &self.spaces[space]);
            row.push(self.render_agent_tab(
                tab,
                space,
                shown,
                current == Some(tab.id),
                agent.color,
                cx,
            ));
        }
        for gone in tabs.gone.iter().filter(|gone| gone.at >= count) {
            row.push(Self::render_gone_tab(gone));
        }
        let follow = (working && !tabs.watch.follows() && current.is_some()).then(|| {
            glass(div())
                .id("agent-follow")
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(26.))
                .px(px(10.))
                .rounded(px(9.))
                .text_size(px(12.5))
                .text_color(rgba(colors().text))
                .cursor_pointer()
                .hover(|pill| pill.bg(rgba(colors().glass_hover)))
                .child(div().size(px(6.)).rounded_full().bg(rgba(agent.color)))
                .child("Follow")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.agent_follow(window, cx);
                    }),
                )
                .with_animation(
                    ("agent-follow-in", tabs.watch.holds),
                    Animation::new(SLIDE).with_easing(super::ease_out_cubic),
                    |pill, along| pill.opacity(along),
                )
        });
        let whole = ROW + ROW_GAP;
        let (shows, slides) = (tabs.row_shows, tabs.row_slides);
        let room = div().flex_none().overflow_hidden().child(
            div()
                .h(px(ROW))
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .children(row),
                )
                .children(follow),
        );
        if slides == 0 {
            return shows.then(|| room.h(px(whole)).into_any_element());
        }
        Some(
            room.with_animation(
                ("agent-tab-row", slides),
                Animation::new(SLIDE).with_easing(super::ease_out_cubic),
                move |room, along| {
                    let out = match shows {
                        true => along,
                        false => 1. - along,
                    };
                    room.h(px(whole * out))
                },
            )
            .into_any_element(),
        )
    }

    fn render_agent_tab(
        &self,
        tab: &super::Tab,
        space: Option<&super::Space>,
        shown: bool,
        current: bool,
        color: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = tab.id;
        let group: SharedString = format!("agent-tab-{id}").into();
        let base = match shown {
            true => glass(div()),
            false => div().border_1().border_color(gpui::transparent_black()),
        };
        // The icon, with the agent's dot on it where it is at.
        let mark = div()
            .relative()
            .flex_none()
            .size(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .child(Self::render_tab_icon(tab, rgba(colors().text_faint).into()))
            .when(current, |mark| {
                mark.child(
                    div()
                        .absolute()
                        .top(px(-3.))
                        .right(px(-3.))
                        .size(px(8.))
                        .rounded_full()
                        .border_1()
                        .border_color(rgba(0xffffffff))
                        .bg(rgba(color)),
                )
            });
        let close = div()
            .id(("agent-tab-close", id))
            .flex_none()
            .size(px(18.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .justify_center()
            .opacity(0.)
            .group_hover(group.clone(), |close| close.opacity(1.))
            .hover(|close| close.bg(rgba(colors().glass_hover)))
            .child(
                gpui::svg()
                    .path("icons/x.svg")
                    .size(px(12.))
                    .text_color(rgba(colors().text_dim)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.agent_person_closes(id, window, cx);
                }),
            );
        base.id(("agent-tab", id))
            .group(group)
            .flex_1()
            .min_w_0()
            .max_w(px(TAB_WIDE))
            .h(px(26.))
            .pl(px(8.))
            .pr(px(4.))
            .rounded(px(9.))
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(px(12.5))
            .cursor_pointer()
            .when(!shown, |tab| {
                tab.hover(|tab| tab.bg(rgba(colors().glass_hover)))
            })
            .child(mark)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgba(match shown {
                        true => colors().text,
                        false => colors().text_dim,
                    }))
                    .child(tab.title(cx)),
            )
            // Which of the person's spaces it is signed in as: that space's
            // icon, faint, as in the space switcher.
            .when_some(space, |tab, space| {
                tab.child(Self::render_space_icon(space, false))
            })
            .child(close)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.agent_person_shows(id, window, cx);
                }),
            )
            // It opens out from nothing, the first time it shows.
            .with_animation(
                ("agent-tab-in", id),
                Animation::new(SLIDE).with_easing(super::ease_out_cubic),
                |tab, along| tab.max_w(px(TAB_WIDE * along)).opacity(along),
            )
            .into_any_element()
    }

    /// A tab just closed, closing up where it was.
    fn render_gone_tab(gone: &Gone) -> AnyElement {
        let mark: AnyElement = match &gone.favicon {
            Some(favicon) => gpui::img(ImageSource::Render(favicon.clone()))
                .size(px(16.))
                .flex_none()
                .rounded(px(3.))
                .into_any_element(),
            None => icon(gone.icon, rgba(colors().text_faint)).into_any_element(),
        };
        div()
            .flex_1()
            .min_w_0()
            .h(px(26.))
            .pl(px(8.))
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(px(12.5))
            .text_color(rgba(colors().text_faint))
            .child(mark)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(gone.title.clone()),
            )
            .with_animation(
                ("agent-tab-out", gone.id),
                Animation::new(SLIDE).with_easing(super::ease_out_cubic),
                |tab, along| tab.max_w(px(TAB_WIDE * (1. - along))).opacity(1. - along),
            )
            .into_any_element()
    }

    /// Dev tool: ORBIT_DEV_AGENT_LOOK=<seconds>:<n> has the person look at
    /// the agent's nth tab (from 1) that long after the window opens, as a
    /// click in the row would; ORBIT_DEV_AGENT_FOLLOW=<seconds> presses
    /// Follow that long after that; ORBIT_DEV_AGENT_CLOSE=<seconds>:<n>
    /// closes the nth tab with its × that long after the window opens; and
    /// ORBIT_DEV_AGENT_CLOSE_WINDOW=<seconds> closes the window then, as
    /// the person would.
    pub(super) fn dev_agent_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pair = |name: &str| {
            let given = crate::dev::var(name).ok()?;
            let (seconds, nth) = given.split_once(':')?;
            let wait = Duration::from_secs_f32(seconds.parse().ok()?);
            let nth: usize = nth.parse().ok()?;
            Some((wait, nth.checked_sub(1)?))
        };
        let follow = crate::dev::var("ORBIT_DEV_AGENT_FOLLOW")
            .ok()
            .and_then(|seconds| seconds.parse::<f32>().ok())
            .map(Duration::from_secs_f32);
        if let Some((wait, nth)) = pair("ORBIT_DEV_AGENT_LOOK") {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update_in(cx, |this, window, cx| {
                    if let Some(tab) = this.agent_row_ids().get(nth).copied() {
                        this.agent_person_shows(tab, window, cx);
                    }
                })
                .ok();
                let Some(follow) = follow else {
                    return;
                };
                cx.background_executor().timer(follow).await;
                this.update_in(cx, |this, window, cx| this.agent_follow(window, cx))
                    .ok();
            })
            .detach();
        }
        let close_window = crate::dev::var("ORBIT_DEV_AGENT_CLOSE_WINDOW")
            .ok()
            .and_then(|seconds| seconds.parse::<f32>().ok())
            .map(Duration::from_secs_f32);
        if let Some(wait) = close_window {
            cx.spawn_in(window, async move |_, cx| {
                cx.background_executor().timer(wait).await;
                cx.update(|window, _| window.remove_window()).ok();
            })
            .detach();
        }
        if let Some((wait, nth)) = pair("ORBIT_DEV_AGENT_CLOSE") {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update_in(cx, |this, window, cx| {
                    if let Some(tab) = this.agent_row_ids().get(nth).copied() {
                        this.agent_person_closes(tab, window, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_follows_the_agent_until_the_person_looks_away() {
        let mut watch = Watch::default();
        assert!(watch.follows());
        assert!(watch.agent_acts(1));
        assert!(watch.agent_acts(2));
        assert_eq!(watch.current(), Some(2));
        // The person looks at another tab: the window stays there while the
        // agent goes on.
        watch.person_shows(1);
        assert!(!watch.follows());
        assert!(!watch.agent_acts(2));
        assert!(!watch.agent_acts(3));
        assert_eq!(watch.current(), Some(3));
        // Follow takes it back to wherever the agent is now.
        assert_eq!(watch.follow(), Some(3));
        assert!(watch.follows());
        assert!(watch.agent_acts(2));
    }

    #[test]
    fn looking_at_the_agents_own_tab_is_following() {
        let mut watch = Watch::default();
        watch.agent_acts(4);
        watch.person_shows(4);
        assert!(watch.follows());
        watch.person_shows(5);
        assert!(!watch.follows());
        // Back on the agent's tab by hand: following again.
        watch.person_shows(4);
        assert!(watch.follows());
    }

    #[test]
    fn the_agent_coming_to_the_tab_looked_at_follows_again() {
        let mut watch = Watch::default();
        watch.agent_acts(1);
        watch.person_shows(2);
        assert!(watch.agent_acts(2));
        assert!(watch.follows());
    }

    #[test]
    fn each_new_look_away_is_counted_once() {
        let mut watch = Watch::default();
        watch.agent_acts(1);
        watch.person_shows(2);
        watch.person_shows(2);
        assert_eq!(watch.holds, 1);
        watch.person_shows(3);
        assert_eq!(watch.holds, 2);
    }

    #[test]
    fn a_closed_tab_is_neither_held_nor_current() {
        let mut watch = Watch::default();
        watch.agent_acts(1);
        watch.person_shows(2);
        watch.closed(2);
        assert!(watch.follows());
        assert_eq!(watch.current(), Some(1));
        watch.closed(1);
        assert_eq!(watch.current(), None);
        assert_eq!(watch.follow(), None);
        // Its calls that name no tab are told the tab they were in closed,
        // until it acts on another.
        assert_eq!(watch.lost(), Some(1));
        watch.agent_acts(3);
        assert_eq!(watch.lost(), None);
    }

    #[test]
    fn shortcuts_count_along_the_row() {
        assert_eq!(tab_for_key(0, false, 3), Some(0));
        assert_eq!(tab_for_key(2, false, 3), Some(2));
        assert_eq!(tab_for_key(3, false, 3), None);
        assert_eq!(tab_for_key(0, true, 3), Some(2));
        assert_eq!(tab_for_key(0, true, 0), None);
        assert_eq!(tab_along(Some(2), 1, 3), Some(0));
        assert_eq!(tab_along(Some(0), -1, 3), Some(2));
        assert_eq!(tab_along(None, 1, 3), Some(0));
        assert_eq!(tab_along(None, -1, 3), Some(2));
        assert_eq!(tab_along(Some(0), 1, 0), None);
    }

    #[test]
    fn the_row_runs_across_spaces_in_the_order_tabs_were_opened() {
        // Three tabs in the Agents space, then the agent went into the
        // person's space and opened one there, then one more in Agents.
        let agents: Vec<u64> = vec![3, 1, 2, 9];
        let personal: Vec<u64> = vec![5];
        let row = row_order([(0, agents.as_slice()), (1, personal.as_slice())], |id| *id);
        let along: Vec<(usize, u64)> = row.into_iter().map(|(space, id)| (space, *id)).collect();
        assert_eq!(along, vec![(0, 1), (0, 2), (0, 3), (1, 5), (0, 9)]);
        // Cmd-4 is the tab in the person's space, wherever it is kept.
        assert_eq!(tab_for_key(3, false, along.len()), Some(3));
        assert_eq!(tab_along(Some(4), 1, along.len()), Some(0));
    }

    #[test]
    fn a_tab_gone_closes_up_where_it_was_in_the_row() {
        // The row was 1 2 5 9; 5 went.
        assert_eq!(gone_at([1, 2, 9], 5), 2);
        assert_eq!(gone_at([2, 5, 9], 1), 0);
        assert_eq!(gone_at([1, 2, 5], 9), 3);
        assert_eq!(gone_at([], 4), 0);
    }
}
