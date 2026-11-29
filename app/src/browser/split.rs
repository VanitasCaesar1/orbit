//! Split View, as Arc has it: two pages side by side, sharing one row in the
//! sidebar. Clicking one makes it the active tab, which is what the toolbar,
//! Cmd-W and find then act on. The gap between them drags to give one more
//! room, and a tab dragged out of the sidebar onto a side of the page splits
//! with what is showing.

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    canvas, div, point, prelude::*, px, rgba, size, AnyElement, Bounds, Context, CursorStyle,
    ElementId, Entity, Focusable, MouseButton, MouseDownEvent, Pixels, Point, Role, SharedString,
    Window,
};
use gpui_cef::Webview;

use super::{BrowserWindow, DraggedTab, DropSlot, Tab, PAGE_GAP};
use crate::style::{colors, glass, icon};

/// How long a dragged tab rests on the middle of another's row before it is
/// there to split with it. A tab only passing does nothing to it.
const SPLIT_DWELL: Duration = Duration::from_millis(130);
/// The band across the middle of a row that is for joining its tab, as how
/// far into the row the dragged tab has come, from 0 to 1. Short of it the
/// tab is still between the two rows, and past it it takes the row's place.
const JOIN_BAND: (f32, f32) = (0.25, 0.7);
/// The same once the row has offered to split: a little wider, so a hand
/// near the band's edge does not flick the offer on and off.
const JOINING_BAND: (f32, f32) = (0.15, 0.8);
/// How long a page that is opened by being dropped into a split stays
/// behind its placeholder at least, and at most: it comes out as soon as it
/// has loaded, and anyway before the wait is worth remarking on. Without
/// this the half is a white sheet until the page has drawn.
const ARRIVE_WAIT: (Duration, Duration) = (Duration::from_millis(250), Duration::from_millis(700));
/// How long a page that was open already stays behind the placeholder it is
/// dropped on: it has been hidden, and has a frame to draw before it shows.
const LANDING_WAIT: Duration = Duration::from_millis(120);
/// How long two pages take to slide into a split, or out of one.
const SPLIT_MOTION: Duration = Duration::from_millis(220);
/// How long a lone page takes to make room for a tab dragged over it.
const MAKE_ROOM: Duration = Duration::from_millis(200);

/// The least of the width either page keeps, however far the gap is dragged.
const MIN_SHARE: f32 = 0.2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Left,
    Right,
}

/// Two tabs that show together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Pair {
    pub(super) left: u64,
    pub(super) right: u64,
    /// How much of the width the left one has, from 0 to 1.
    pub(super) share: f32,
    /// The one whose row in the sidebar the two share, so that changing
    /// sides moves nothing in the sidebar.
    pub(super) host: u64,
}

impl Pair {
    pub(super) fn new(left: u64, right: u64) -> Self {
        Self {
            left,
            right,
            share: 0.5,
            host: left,
        }
    }

    fn has(&self, tab: u64) -> bool {
        self.left == tab || self.right == tab
    }

    fn side(&self, tab: u64) -> Side {
        if self.left == tab {
            Side::Left
        } else {
            Side::Right
        }
    }

    fn at(&self, side: Side) -> u64 {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }

    fn other(&self, tab: u64) -> u64 {
        if self.left == tab {
            self.right
        } else {
            self.left
        }
    }

    /// The same two, each where the other was, with the width it had there.
    fn swapped(self) -> Self {
        Self {
            left: self.right,
            right: self.left,
            ..self
        }
    }
}

/// How much of a page area `width` wide, starting at `left`, the left page
/// has with the gap's left edge at `gap_left`.
fn share_at(gap_left: f32, left: f32, width: f32) -> f32 {
    let room = width - PAGE_GAP;
    if room <= 0. {
        return 0.5;
    }
    ((gap_left - left) / room).clamp(MIN_SHARE, 1. - MIN_SHARE)
}

/// Which side a tab let go at `x` would take, in a page area `width` wide
/// starting at `left`: the half it is over.
fn drop_side(x: f32, left: f32, width: f32) -> Option<Side> {
    if x < left || x > left + width {
        None
    } else if x < left + width / 2. {
        Some(Side::Left)
    } else {
        Some(Side::Right)
    }
}

/// What shows after `dragged` is dropped on `side` of the page, with `active`
/// the tab showing and `showing` its pair if it has one. A tab from elsewhere
/// takes that side, beside whatever was on the other. One of the two showing
/// changes sides. `None` if nothing would change.
fn after_drop(showing: Option<Pair>, active: u64, dragged: u64, side: Side) -> Option<Pair> {
    let kept = match showing {
        Some(pair) if pair.has(dragged) => {
            return (pair.side(dragged) != side).then(|| pair.swapped());
        }
        Some(pair) => pair.other(pair.at(side)),
        None if dragged == active => return None,
        None => active,
    };
    let (left, right) = match side {
        Side::Left => (dragged, kept),
        Side::Right => (kept, dragged),
    };
    Some(Pair {
        left,
        right,
        share: showing.map_or(0.5, |pair| pair.share),
        // The row stays where the tab that was already showing has it.
        host: kept,
    })
}

/// What a tab dragged over another's row is there for, by how far in it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowZone {
    /// Just in from its own side: between the two rows, where nothing
    /// happens, so a tab can be held next to another without joining it.
    Between,
    /// Across the middle: resting here, it is to split with the row's tab.
    Join,
    /// Most of the way across: it takes the row's place.
    Past,
}

/// `at` is how far down the row the pointer is, from 0 to 1, `from_above`
/// whether the dragged tab's own row lies above this one, and `joining`
/// whether the row has already offered to split.
fn row_zone(at: f32, from_above: bool, joining: bool) -> RowZone {
    let depth = if from_above { at } else { 1. - at };
    let (near, far) = if joining { JOINING_BAND } else { JOIN_BAND };
    if depth < near {
        RowZone::Between
    } else if depth > far {
        RowZone::Past
    } else {
        RowZone::Join
    }
}

/// Two pages sliding into a split, or out of one. While it lasts the pages
/// keep the largest size they have in it and only the frames around them
/// move, cutting off what does not fit: Chromium lays a page out again far
/// slower than a frame, and a page resized in one go shows as a black gap
/// until it has.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Motion {
    /// The two, as they lie.
    pair: Pair,
    /// How much of the width the left one has at the start and at the end,
    /// from 0 to 1. Either may be none of it, or all.
    from: f32,
    to: f32,
    since: Instant,
    /// The one that is leaving, when the split is ending: it shows until
    /// it has slid away, though the two are a pair no more.
    gone: Option<u64>,
}

impl Motion {
    /// How much of the width the left page has now, or `None` once it is
    /// over.
    fn share(&self) -> Option<f32> {
        let eased = super::eased_since(self.since, SPLIT_MOTION)?;
        Some(self.from + (self.to - self.from) * eased)
    }
}

/// Where a tab was among its space's tabs when a drag picked it up.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Origin {
    id: u64,
    index: usize,
    pinned: bool,
    folder: Option<u64>,
}

/// A dragged tab over another tab's row in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OverRow {
    dragged: u64,
    target: u64,
    /// Which half of the row the pointer is over: where the dragged tab
    /// would be of the two.
    side: Side,
    /// Since when it has been on the middle of the row.
    since: Instant,
    /// It has rested there: the row offers to split, and let go, the two
    /// do.
    settled: bool,
}

/// Which tabs show together. A tab is in one pair at most.
#[derive(Default)]
pub(super) struct Splits {
    pairs: Vec<Pair>,
    /// The other half of the pair showing, while it has been shown.
    shown: Option<(u64, Entity<Webview>)>,
    /// Where the pages are in the window, as last drawn.
    area: Rc<Cell<Bounds<Pixels>>>,
    /// While the gap between two pages is dragged: how far right of the
    /// gap's left edge the pointer grabbed it.
    resizing: Option<f32>,
    /// The side a tab being dragged over the page would take.
    drop: Option<Side>,
    /// A tab of a pair that has been dragged out of the row the two share.
    /// They show together until it is let go, and in the sidebar apart.
    parting: Option<u64>,
    /// A tab whose page was first opened by its landing in a split, and
    /// since when: it stays behind a placeholder until it has drawn.
    arriving: Option<(u64, Instant)>,
    /// The least `arriving` stays behind its placeholder.
    arriving_wait: Duration,
    /// Where the tab in hand was in the sidebar when it was picked up.
    origin: Option<Origin>,
    /// Whether the row a tab is held over offers to split, for the tab's
    /// preview to see.
    joining: Rc<Cell<bool>>,
    /// The split sliding open or shut, if one is.
    motion: Option<Motion>,
    /// The pages kept at a size of their own while something slides.
    held: Vec<Entity<Webview>>,
    /// Set by the dev tool that lights a side up with no drag going on.
    dev_drag: bool,
    /// Where in its preview the pointer has hold of a tab in hand.
    grab: Rc<Cell<Point<Pixels>>>,
    /// Where the preview of a tab in hand is, in the window.
    in_hand: Option<Bounds<Pixels>>,
    /// Since when a dragged tab has had a side of the page to take.
    drop_since: Option<Instant>,
    /// A tab being dragged over another's row in the sidebar.
    over_row: Option<OverRow>,
}

/// Where the left page, the gap and the right page are in a page area, with
/// the left page having `share` of the room.
fn halves(area: Bounds<Pixels>, share: f32) -> (Bounds<Pixels>, Bounds<Pixels>) {
    let room = (f32::from(area.size.width) - PAGE_GAP).max(0.);
    let left = room * share;
    let height = area.size.height;
    (
        Bounds::new(area.origin, size(px(left), height)),
        Bounds::new(
            area.origin + point(px(left + PAGE_GAP), px(0.)),
            size(px(room - left), height),
        ),
    )
}

impl Splits {
    pub(super) fn join(&mut self, left: u64, right: u64) {
        self.put(Pair::new(left, right));
    }

    /// Pairs two tabs, ending whatever pairs they were in.
    fn put(&mut self, pair: Pair) {
        self.leave(pair.left);
        self.leave(pair.right);
        self.pairs.push(pair);
    }

    /// Takes `tab` out of its pair, which leaves the other one on its own.
    pub(super) fn leave(&mut self, tab: u64) {
        self.pairs.retain(|pair| !pair.has(tab));
    }

    /// Ends the pairs of tabs that are gone.
    fn keep_only(&mut self, exists: impl Fn(u64) -> bool) {
        self.pairs
            .retain(|pair| exists(pair.left) && exists(pair.right));
    }

    pub(super) fn pair(&self, tab: u64) -> Option<Pair> {
        self.pairs.iter().copied().find(|pair| pair.has(tab))
    }

    pub(super) fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    /// Puts back a pair from the last run.
    pub(super) fn restore(&mut self, pair: Pair) {
        if pair.left != pair.right {
            self.put(Pair {
                share: pair.share.clamp(MIN_SHARE, 1. - MIN_SHARE),
                ..pair
            });
        }
    }

    pub(super) fn partner(&self, tab: u64) -> Option<u64> {
        self.pair(tab).map(|pair| pair.other(tab))
    }

    /// Whether going from `from` to `to` stays within a pair.
    pub(super) fn together(&self, from: Option<u64>, to: u64) -> bool {
        from.is_some_and(|from| self.partner(from) == Some(to))
    }

    /// Whether `tab` is the one of a pair that is in the other's row.
    fn is_guest(&self, tab: u64) -> bool {
        self.pair(tab).is_some_and(|pair| pair.host != tab)
    }

    fn set_share(&mut self, tab: u64, share: f32) {
        if let Some(pair) = self.pairs.iter_mut().find(|pair| pair.has(tab)) {
            pair.share = share.clamp(MIN_SHARE, 1. - MIN_SHARE);
        }
    }
}

impl BrowserWindow {
    /// Whether the tab's page is on screen.
    pub(super) fn shows_tab(&self, id: u64) -> bool {
        self.active == Some(id) || self.active.and_then(|tab| self.partner_in_view(tab)) == Some(id)
    }

    pub(super) fn partner_in_view(&self, tab: u64) -> Option<u64> {
        self.links
            .splits
            .partner(tab)
            .filter(|partner| self.in_view(*partner))
    }

    /// The tab `tab` shares its row in the sidebar with. None for one being
    /// dragged out of that row, and for the one it leaves there.
    pub(super) fn row_partner(&self, tab: u64) -> Option<u64> {
        let partner = self.partner_in_view(tab)?;
        let parting = self.links.splits.parting;
        (parting != Some(tab) && parting != Some(partner)).then_some(partner)
    }

    /// One of a pair is in the other's row, unless the other is off in
    /// another space.
    pub(super) fn has_own_row(&self, id: u64) -> bool {
        !self.links.splits.is_guest(id) || self.row_partner(id).is_none()
    }

    /// The pair showing: the active tab's, with its other half in view.
    fn pair_showing(&self) -> Option<Pair> {
        let active = self.active?;
        self.partner_in_view(active)?;
        self.links.splits.pair(active)
    }

    pub(super) fn row_title(&self, tab: &Tab, cx: &gpui::App) -> String {
        let partner = self
            .row_partner(tab.id)
            .and_then(|partner| self.all_tabs().find(|other| other.id == partner));
        let on_the_right = self
            .links
            .splits
            .pair(tab.id)
            .is_some_and(|pair| pair.side(tab.id) == Side::Right);
        // As they lie on screen, whichever of them has the row.
        match partner {
            Some(partner) if on_the_right => format!("{} | {}", partner.label(cx), tab.label(cx)),
            Some(partner) => format!("{} | {}", tab.label(cx), partner.label(cx)),
            None => tab.label(cx),
        }
    }

    /// Splits the active tab with `id`, the active one on the left.
    pub(super) fn split_with(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active.filter(|active| *active != id) else {
            return;
        };
        if !self.in_view(id) {
            return;
        }
        self.links.splits.join(active, id);
        self.note_arrival(id);
        self.slide_split_open(id);
        if self.profile_ready_for(id, window, cx) {
            self.load_tab(id, false, window, cx);
        }
        // It may have a video that floated when it was last left.
        self.land_video_of(id, cx);
        cx.notify();
    }

    /// Splits the active tab with the last one used, or ends its split.
    pub(super) fn toggle_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        if self.links.splits.partner(active).is_some() {
            self.end_split(active, cx);
            return;
        }
        let other = self
            .recent
            .iter()
            .copied()
            .find(|id| *id != active && self.in_view(*id));
        match other {
            Some(other) => self.split_with(other, window, cx),
            None => self.show_toast("Open another tab first", cx),
        }
    }

    /// A click in the other half of a split moves the keyboard there, and
    /// the active tab with it.
    pub(super) fn watch_split_focus(
        tab_id: u64,
        webview: &Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = webview.focus_handle(cx);
        cx.on_focus_in(&handle, window, move |this, window, cx| {
            if this.links.splits.together(this.active, tab_id) {
                this.activate(tab_id, window, cx);
            }
        })
        .detach();
    }

    /// Shows the active tab's other half, and hides the one that was showing
    /// if it no longer is. Tabs change in many ways, and this way each of
    /// them needs to know nothing about splits. Runs on every render.
    pub(super) fn sync_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A drag that ended without a word, cancelled say, leaves nothing
        // behind: a tab still in hand would keep its holes in the page,
        // and the page under them deaf to the pointer.
        if self.dragging_tab.is_some() && !cx.has_active_drag() && !self.links.splits.dev_drag {
            self.dragging_tab = None;
            self.links.splits.drop = None;
            self.links.splits.drop_since = None;
            self.links.splits.over_row = None;
            self.links.splits.in_hand = None;
            self.links.splits.parting = None;
        }
        if !cx.has_active_drag() {
            self.links.splits.origin = None;
        }
        self.links.splits.joining.set(self.split_target().is_some());
        // A page that landed in a split comes out from behind its
        // placeholder once it has loaded, or has had long enough.
        if let Some((tab, since)) = self.links.splits.arriving {
            let page = self.all_tabs().find(|other| other.id == tab);
            let page = page.and_then(|tab| tab.webview.as_ref());
            let waited = since.elapsed();
            let loaded = page.is_some_and(|page| !page.read(cx).is_loading());
            let least = self.links.splits.arriving_wait;
            if (loaded && waited >= least) || waited >= ARRIVE_WAIT.1 {
                self.links.splits.arriving = None;
            } else {
                window.request_animation_frame();
            }
        }
        let mut splits = std::mem::take(&mut self.links.splits);
        splits.keep_only(|tab| self.all_tabs().any(|other| other.id == tab));
        self.links.splits = splits;

        // A slide runs until it is over, or until the page showing is no
        // longer one of its two.
        if let Some(motion) = self.links.splits.motion {
            let ours = self.active.is_some_and(|active| motion.pair.has(active));
            let share = motion
                .share()
                .filter(|_| ours && !self.is_page_fullscreen());
            log::debug!(target: "split", "slide: left has {share:?}");
            if share.is_none() {
                self.links.splits.motion = None;
            }
            // One more frame after the last, to settle in.
            window.request_animation_frame();
        }
        self.sync_split_holds(cx);

        // A page in fullscreen has the window to itself. A page sliding out
        // of a split shows beside the one that stays until it is gone.
        let leaving = self.links.splits.motion.and_then(|motion| motion.gone);
        let wanted = self
            .active
            .filter(|_| !self.is_page_fullscreen())
            .and_then(|tab| {
                let leaving = leaving.filter(|gone| *gone != tab && self.in_view(*gone));
                self.partner_in_view(tab).or(leaving)
            });
        let page = wanted.and_then(|id| {
            let tab = self.all_tabs().find(|tab| tab.id == id)?;
            tab.webview.clone().map(|webview| (id, webview))
        });
        // Its tab can stay while its page is replaced.
        if wanted == self.links.splits.shown.as_ref().map(|(id, _)| *id)
            && page == self.links.splits.shown
        {
            return;
        }
        let leaving = std::mem::replace(&mut self.links.splits.shown, page.clone());
        // Not from inside rendering: CEF may run the message loop.
        cx.defer_in(window, move |this, window, cx| {
            if let Some((id, webview)) = leaving {
                let shown = this.links.splits.shown.as_ref().map(|(id, _)| *id);
                if this.active != Some(id) && shown != Some(id) {
                    // Out of a split, or replaced in one: as for any tab left.
                    if !this.is_page_fullscreen() {
                        this.float_video_of(id, cx);
                    }
                    webview.read(cx).set_hidden(true);
                }
            }
            match page {
                Some((id, webview)) => {
                    webview.read(cx).set_hidden(false);
                    this.land_video_of(id, cx);
                }
                // Never opened: the next render shows it.
                None => {
                    if let Some(id) = wanted {
                        if this.profile_ready_for(id, window, cx) {
                            this.load_tab(id, false, window, cx);
                            cx.notify();
                        }
                    }
                }
            }
        });
    }

    // Dragging the gap

    fn start_split_resize(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(pair) = self.pair_showing() else {
            return;
        };
        let (left, _) = halves(self.links.splits.area.get(), pair.share);
        self.links.splits.resizing = Some(f32::from(event.position.x - left.right()));
        cx.notify();
    }

    /// The pointer moved, perhaps with the gap in hand.
    pub(super) fn resize_split_to(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(grab) = self.links.splits.resizing else {
            return;
        };
        let Some(active) = self.active else {
            return;
        };
        let area = self.links.splits.area.get();
        let share = share_at(
            f32::from(x) - grab,
            f32::from(area.origin.x),
            f32::from(area.size.width),
        );
        self.links.splits.set_share(active, share);
        cx.notify();
    }

    pub(super) fn finish_split_resize(&mut self, cx: &mut Context<Self>) {
        if self.links.splits.resizing.take().is_some() {
            cx.notify();
        }
    }

    // A tab dragged onto the page

    /// What would show if `dragged` were let go on `side`.
    fn pair_after_drop(&self, dragged: u64, side: Side) -> Option<Pair> {
        let active = self.active?;
        if !self.in_view(dragged) || self.is_page_fullscreen() {
            return None;
        }
        after_drop(self.pair_showing(), active, dragged, side)
    }

    /// A tab is being dragged, at `at`: over a side of the page it would
    /// take, that side lights up.
    pub(super) fn drag_tab_over_page(
        &mut self,
        dragged: u64,
        at: Point<Pixels>,
        over_sidebar: bool,
        cx: &mut Context<Self>,
    ) {
        let area = self.links.splits.area.get();
        let side = (!over_sidebar && area.contains(&at))
            .then(|| {
                drop_side(
                    f32::from(at.x),
                    f32::from(area.origin.x),
                    f32::from(area.size.width),
                )
            })
            .flatten()
            .filter(|side| self.pair_after_drop(dragged, *side).is_some());
        if side.is_some() {
            self.dragging_tab = Some(dragged);
        }
        if side != self.links.splits.drop {
            // Changing sides is not starting over: the room is made already.
            self.links.splits.drop_since = match (side, self.links.splits.drop_since) {
                (None, _) => None,
                (Some(_), None) => Some(Instant::now()),
                (Some(_), since) => since,
            };
            self.links.splits.drop = side;
            cx.notify();
        }
    }

    /// The drag is over. If the tab was let go over a side of the page, it
    /// splits there, and this says so.
    pub(super) fn drop_tab_on_page(
        &mut self,
        dragged: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(side) = self.links.splits.drop.take() else {
            return false;
        };
        cx.notify();
        let parted = self.links.splits.parting.take();
        let Some(pair) = self.pair_after_drop(dragged, side) else {
            // A half taken out of its row and let go on its own side of
            // the page stays where it was.
            let stays = parted.is_some() && self.links.splits.pair(dragged).is_some();
            if stays {
                self.return_to_origin(dragged, cx);
            }
            return stays;
        };
        self.links.splits.put(pair);
        // Whatever rows it crossed on its way out, it has not moved.
        self.return_to_origin(dragged, cx);
        self.note_landing(dragged);
        if self.profile_ready_for(dragged, window, cx) {
            self.load_tab(dragged, false, window, cx);
        }
        // It may have a video that floated when it was last left.
        self.land_video_of(dragged, cx);
        true
    }

    /// The tab in hand, as it was in the sidebar when it was picked up.
    pub(super) fn note_drag_origin(&mut self, dragged: u64) {
        if self
            .links
            .splits
            .origin
            .is_some_and(|origin| origin.id == dragged)
        {
            return;
        }
        self.links.splits.origin = self.index_of(dragged).map(|index| {
            let tab = &self.tabs()[index];
            Origin {
                id: dragged,
                index,
                pinned: tab.pinned,
                folder: tab.folder,
            }
        });
    }

    /// Puts the tab in hand back where it was picked up: a drag that ends
    /// on the page has only crossed the sidebar, and changes nothing there.
    fn return_to_origin(&mut self, dragged: u64, cx: &mut Context<Self>) {
        let origin = self.links.splits.origin.take();
        let Some(origin) = origin.filter(|origin| origin.id == dragged) else {
            return;
        };
        // Among the favorites now, it stays there.
        let Some(now) = self.index_of(dragged) else {
            return;
        };
        let tabs = self.tabs_mut();
        let mut tab = tabs.remove(now);
        tab.pinned = origin.pinned;
        tab.folder = origin.folder;
        let index = origin.index.min(tabs.len());
        tabs.insert(index, tab);
        self.save_spaces(cx);
    }

    /// `tab` is about to show in a split. If its page has never been
    /// opened, it stays behind a placeholder until it has something to show.
    fn note_arrival(&mut self, tab: u64) {
        let unopened = self
            .all_tabs()
            .find(|other| other.id == tab)
            .is_some_and(|tab| tab.webview.is_none());
        if unopened {
            self.links.splits.arriving = Some((tab, Instant::now()));
            self.links.splits.arriving_wait = ARRIVE_WAIT.0;
        }
    }

    /// `tab` has been dropped on the placeholder for its half of the page.
    /// The placeholder stays until the page has drawn: a page opened before
    /// only needs a moment, having been hidden.
    fn note_landing(&mut self, tab: u64) {
        self.note_arrival(tab);
        if self.links.splits.arriving.is_none() {
            self.links.splits.arriving = Some((tab, Instant::now()));
            self.links.splits.arriving_wait = LANDING_WAIT;
        }
    }

    /// Where the half of a page still behind its placeholder is.
    fn arriving_place(&self) -> Option<Bounds<Pixels>> {
        let (tab, _) = self.links.splits.arriving?;
        let pair = self.pair_showing().filter(|pair| pair.has(tab))?;
        // Sliding in, it is where the slide has got to.
        let sliding = self
            .links
            .splits
            .motion
            .filter(|motion| motion.pair == pair);
        let share = sliding
            .and_then(|motion| motion.share())
            .unwrap_or(pair.share);
        let (left, right) = halves(self.links.splits.area.get(), share);
        Some(match pair.side(tab) {
            Side::Left => left,
            Side::Right => right,
        })
    }

    /// Where the side a dragged tab would take is, in the window.
    fn drop_place(&self) -> Option<(Side, Bounds<Pixels>)> {
        self.dragging_tab?;
        let side = self.links.splits.drop?;
        let share = self.pair_showing().map_or(0.5, |pair| pair.share);
        let (left, right) = halves(self.links.splits.area.get(), share);
        Some((
            side,
            match side {
                Side::Left => left,
                Side::Right => right,
            },
        ))
    }

    // A tab dragged onto another in the sidebar

    /// `dragged` is over the row of `target`, `at` of the way down it. Says
    /// whether it should take the row's place now: once it is most of the
    /// way across. Resting on the middle it is to split with the tab, and
    /// short of that it is between the two and nothing happens.
    pub(super) fn drag_tab_onto_row(
        &mut self,
        dragged: u64,
        target: u64,
        at: f32,
        across: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let side = if across < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let from_above = self
            .index_of(dragged)
            .zip(self.index_of(target))
            .map(|(dragged, target)| dragged < target);
        let can_split = dragged != target
            && self.in_view(dragged)
            && self.in_view(target)
            && self.links.splits.partner(dragged) != Some(target);
        // A tab from another list, or one with nothing to split with here,
        // just takes the place.
        let Some(from_above) = from_above.filter(|_| can_split) else {
            self.drag_tab_off_row(target, cx);
            return true;
        };
        if self.dragging_tab != Some(dragged) {
            self.dragging_tab = Some(dragged);
            cx.notify();
        }
        let over = self
            .links
            .splits
            .over_row
            .filter(|over| over.dragged == dragged && over.target == target);
        let joining = over.is_some_and(|over| over.settled);
        match row_zone(at, from_above, joining) {
            RowZone::Past => {
                self.links.splits.over_row = None;
                if joining {
                    cx.notify();
                }
                true
            }
            RowZone::Between => {
                self.drag_tab_off_row(target, cx);
                false
            }
            RowZone::Join => {
                match over {
                    // The half it is over follows the pointer.
                    Some(over) if over.side != side => {
                        self.links.splits.over_row = Some(OverRow { side, ..over });
                        if over.settled {
                            cx.notify();
                        }
                    }
                    Some(_) => {}
                    None => self.rest_on_row(dragged, target, side, cx),
                }
                false
            }
        }
    }

    /// The dragged tab has come onto the middle of a row. If it is still
    /// there in a moment, the row offers to split.
    fn rest_on_row(&mut self, dragged: u64, target: u64, side: Side, cx: &mut Context<Self>) {
        let since = Instant::now();
        self.links.splits.over_row = Some(OverRow {
            dragged,
            target,
            side,
            since,
            settled: false,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SPLIT_DWELL).await;
            this.update(cx, |this, cx| {
                let over = this.links.splits.over_row.as_mut();
                // Still the same visit to the same row.
                if let Some(over) = over.filter(|over| {
                    over.dragged == dragged && over.target == target && over.since == since
                }) {
                    over.settled = true;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The dragged tab is no longer over the row of `target`.
    pub(super) fn drag_tab_off_row(&mut self, target: u64, cx: &mut Context<Self>) {
        let over = self.links.splits.over_row;
        if let Some(over) = over.filter(|over| over.target == target) {
            self.links.splits.over_row = None;
            if over.settled {
                cx.notify();
            }
        }
    }

    /// The tab whose row a dragged tab has rested on, to split with.
    pub(super) fn split_target(&self) -> Option<u64> {
        self.settled_over_row().map(|over| over.target)
    }

    fn settled_over_row(&self) -> Option<OverRow> {
        self.dragging_tab?;
        self.links.splits.over_row.filter(|over| over.settled)
    }

    /// The drag is over. Let go resting on another tab's row, the dragged
    /// tab shows beside it, on the side of the row it was over, and this
    /// says so. The row stays the tab's that had it.
    pub(super) fn drop_tab_on_row(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // A half taken out of its row and let go in the sidebar has left
        // the split. Over the page it may be going back: see
        // `drop_tab_on_page`.
        if self.links.splits.drop.is_none() {
            if let Some(parted) = self.links.splits.parting.take() {
                self.end_split(parted, cx);
            }
        }
        let Some(over) = self.links.splits.over_row.take() else {
            return false;
        };
        cx.notify();
        let (dragged, target) = (over.dragged, over.target);
        if !over.settled || !self.in_view(dragged) || !self.in_view(target) {
            return false;
        }
        let (left, right) = match over.side {
            Side::Left => (dragged, target),
            Side::Right => (target, dragged),
        };
        self.links.splits.put(Pair {
            host: target,
            ..Pair::new(left, right)
        });
        self.note_arrival(dragged);
        // The two show now, whichever of them was showing already.
        if self.active != Some(target) && self.active != Some(dragged) {
            self.activate(target, window, cx);
        }
        let newcomer = if self.active == Some(dragged) {
            target
        } else {
            dragged
        };
        self.note_arrival(newcomer);
        self.slide_split_open(newcomer);
        // Both show now, and either may have a video that floated.
        self.land_video_of(dragged, cx);
        self.land_video_of(target, cx);
        true
    }

    /// Ends the split `tab` is in: each of the two has a row again.
    pub(super) fn separate_split(&mut self, tab: u64, cx: &mut Context<Self>) {
        self.end_split(tab, cx);
    }

    /// Ends the split `tab` is in. If the two are showing, the one that
    /// stays slides out to the full width as the other slides away.
    fn end_split(&mut self, tab: u64, cx: &mut Context<Self>) {
        let showing = self.pair_showing().filter(|pair| pair.has(tab));
        self.links.splits.leave(tab);
        if let Some((pair, active)) = showing.zip(self.active) {
            let to = match pair.side(active) {
                Side::Left => 1.,
                Side::Right => 0.,
            };
            self.links.splits.motion = Some(Motion {
                pair,
                from: pair.share,
                to,
                since: Instant::now(),
                gone: Some(pair.other(active)),
            });
        }
        cx.notify();
    }

    /// `newcomer` has just been paired with the page showing: it slides in
    /// from its side as the other makes room. It comes in behind a
    /// placeholder, and shows once it is in place: a page that was hidden,
    /// or never opened, has nothing drawn to slide in with.
    fn slide_split_open(&mut self, newcomer: u64) {
        let Some(pair) = self.links.splits.pair(newcomer) else {
            return;
        };
        if self.active != Some(pair.other(newcomer)) {
            return;
        }
        self.note_arrival(newcomer);
        if self.links.splits.arriving.is_none() {
            self.links.splits.arriving = Some((newcomer, Instant::now()));
            self.links.splits.arriving_wait = SPLIT_MOTION + Duration::from_millis(30);
        }
        let from = match pair.side(newcomer) {
            Side::Left => 0.,
            Side::Right => 1.,
        };
        self.links.splits.motion = Some(Motion {
            pair,
            from,
            to: pair.share,
            since: Instant::now(),
            gone: None,
        });
    }

    /// The split as it is drawn this frame: the two that show, and how
    /// much of the width the left one has. In a slide that is not the
    /// pair's own share, and at the end of a split not a pair at all.
    fn split_drawn(&self, active: u64, partner: u64) -> Option<(Pair, f32, bool)> {
        let motion = self
            .links
            .splits
            .motion
            .filter(|motion| motion.pair.has(active) && motion.pair.other(active) == partner);
        if let Some((motion, share)) = motion.and_then(|motion| Some((motion, motion.share()?))) {
            return Some((motion.pair, share, true));
        }
        let pair = self.links.splits.pair(active)?;
        (pair.other(active) == partner).then_some((pair, pair.share, false))
    }

    /// Keeps the pages that are sliding at the largest size they have on the
    /// way, and lets go of those that have arrived. Runs on every render.
    fn sync_split_holds(&mut self, cx: &mut Context<Self>) {
        let area = self.links.splits.area.get();
        let width = f32::from(area.size.width);
        let room = (width - PAGE_GAP).max(1.);
        // All of the width is the page alone, with no gap beside it.
        let wide = |share: f32| if share >= 1. { width } else { room * share };
        let page_of = |this: &Self, id: u64| {
            let tab = this.all_tabs().find(|tab| tab.id == id)?;
            tab.webview.clone()
        };
        let mut wanted: Vec<(Entity<Webview>, f32)> = Vec::new();
        if let Some(motion) = self.links.splits.motion {
            let (left, right) = (motion.from.max(motion.to), 1. - motion.from.min(motion.to));
            for (id, share) in [(motion.pair.left, left), (motion.pair.right, right)] {
                if let Some(page) = page_of(self, id) {
                    wanted.push((page, wide(share)));
                }
            }
        } else if self.making_room() {
            // A lone page making room for a tab held over it.
            if let Some(page) = self.active.and_then(|active| page_of(self, active)) {
                wanted.push((page, width));
            }
        }
        let held = std::mem::take(&mut self.links.splits.held);
        for page in held {
            if !wanted.iter().any(|(kept, _)| *kept == page) {
                page.read(cx).hold_size(None);
            }
        }
        for (page, width) in &wanted {
            if width.is_finite() && *width >= 1. && area.size.height > px(0.) {
                let hold = size(px(*width), area.size.height);
                page.read(cx).hold_size(Some(hold));
            }
        }
        self.links.splits.held = wanted.into_iter().map(|(page, _)| page).collect();
    }

    /// Whether a lone page is still on its way aside for a tab held over it.
    fn making_room(&self) -> bool {
        let since = self.links.splits.drop_since;
        self.drop_place().is_some()
            && self.pair_showing().is_none()
            && since.is_some_and(|since| since.elapsed() < MAKE_ROOM)
    }

    // In the sidebar

    /// A tab of a pair is being dragged, and has left the row the two share.
    /// In the sidebar they are apart from now on, each with a row, but they
    /// go on showing together until the tab is let go: only then is it
    /// known whether it leaves, or goes back beside the other.
    fn drag_out_of_split(&mut self, dragged: u64, cx: &mut Context<Self>) {
        if self.links.splits.partner(dragged).is_none()
            || self.links.splits.parting == Some(dragged)
        {
            return;
        }
        self.links.splits.parting = Some(dragged);
        self.dragging_tab = Some(dragged);
        cx.notify();
    }

    /// The row two tabs that show together share, as Arc has it: one pane
    /// with a half for each, as they lie on screen, and the two alike. A
    /// click on a half goes to that tab, a right-click opens its menu, where
    /// the two can be separated, and a half dragged out of the row leaves
    /// the split.
    pub(super) fn render_split_row(
        &self,
        tab: &Tab,
        partner: &Tab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = tab.id;
        let partner_id = partner.id;
        let showing = self.shows_tab(id);
        let on_the_right = self
            .links
            .splits
            .pair(id)
            .is_some_and(|pair| pair.side(id) == Side::Right);
        let (left, right) = if on_the_right {
            (partner, tab)
        } else {
            (tab, partner)
        };
        // Raised while the two show, as a lone tab's row is, and under the
        // pointer nearly so: the pane around the two comes up whole.
        let group = SharedString::from(format!("split-row-{id}"));
        let row = if showing {
            glass(div())
        } else {
            div()
                .border_1()
                .border_color(gpui::transparent_black())
                .group(group.clone())
                .hover(|style| {
                    style
                        .bg(rgba(colors().glass))
                        .border_color(rgba(colors().stroke))
                })
        };
        let row = Self::tab_drop_zone(row, DropSlot::Tab(id), cx);
        row.id(ElementId::NamedInteger("tab".into(), id))
            .role(Role::Group)
            .aria_label(SharedString::from(self.row_title(tab, cx)))
            .on_drag_move(cx.listener(
                move |this, event: &gpui::DragMoveEvent<DraggedTab>, _, cx| {
                    let dragged = event.drag(cx).id;
                    let ours = dragged == id || dragged == partner_id;
                    if ours && !event.bounds.contains(&event.event.position) {
                        this.drag_out_of_split(dragged, cx);
                    }
                },
            ))
            .flex()
            .gap(px(2.))
            .h(px(34.))
            .p(px(2.))
            .rounded(px(10.))
            .text_sm()
            .when(self.split_target() == Some(id), |row| {
                row.bg(rgba(colors().glass_active))
            })
            .child(self.render_split_half(left, showing, &group, cx))
            .child(self.render_split_half(right, showing, &group, cx))
            .into_any_element()
    }

    /// The row of a tab that another is held over to split with, as Arc
    /// shows it: the row as it would be, with room for the one in hand in
    /// the half the pointer is over and the tab in the other.
    pub(super) fn render_split_preview_row(&self, tab: &Tab, cx: &mut Context<Self>) -> AnyElement {
        let id = tab.id;
        let color = rgba(colors().text);
        let label = SharedString::from(tab.label(cx));
        let part = || {
            div()
                .flex_1()
                .flex_basis(px(0.))
                .min_w_0()
                .overflow_hidden()
                .h_full()
                .rounded(px(8.))
        };
        // The same row to the drag: where it is and what it takes.
        let row = Self::tab_drop_zone(glass(div()), DropSlot::Tab(id), cx);
        row.id(ElementId::NamedInteger("tab".into(), id))
            .role(Role::Tab)
            .aria_label(label.clone())
            .flex()
            .gap(px(2.))
            .h(px(34.))
            .p(px(2.))
            .rounded(px(10.))
            .text_sm()
            .text_color(color)
            .map(|row| {
                let there = part()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(6.))
                    .bg(rgba(colors().glass))
                    .child(Self::render_tab_icon(tab, color.into()))
                    .child(div().flex_1().min_w_0().truncate().child(label));
                let room = part().bg(rgba(colors().glass_active));
                let on_the_left = self
                    .settled_over_row()
                    .is_some_and(|over| over.side == Side::Left);
                if on_the_left {
                    row.child(room).child(there)
                } else {
                    row.child(there).child(room)
                }
            })
            .into_any_element()
    }

    /// One tab's half of the row. `showing` is whether the two are on
    /// screen: then both are lit alike, whichever has the keyboard.
    fn render_split_half(
        &self,
        tab: &Tab,
        showing: bool,
        row: &SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = tab.id;
        let color = if showing {
            rgba(colors().text)
        } else {
            rgba(colors().text_dim)
        };
        let label = SharedString::from(tab.label(cx));
        let dragged = DraggedTab {
            id,
            title: label.clone(),
            icon: tab.icon,
            favicon: tab.favicon.clone(),
            ground: self.space().theme.tint().0,
            joining: self.tab_joining(),
        };
        let hovered = self.hovered_tab == Some(id) && self.dragging_tab.is_none();
        let close = hovered.then(|| {
            const GROUP: &str = "close-half";
            div()
                .id(ElementId::NamedInteger("close-half".into(), id))
                .role(Role::Button)
                .aria_label(if tab.pinned {
                    "Unload Tab"
                } else {
                    "Close Tab"
                })
                .group(GROUP)
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(22.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|style| style.bg(rgba(colors().glass_hover)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_tab(id, window, cx)
                }))
                .child(icon(
                    if tab.pinned { "minus" } else { "x" },
                    rgba(colors().text_dim),
                ))
        });
        div()
            .id(ElementId::NamedInteger("split-half".into(), id))
            .role(Role::Tab)
            .aria_label(label.clone())
            .aria_selected(self.active == Some(id))
            .on_drag(dragged, {
                let held = self.tab_grab();
                move |dragged, grab, _, cx| {
                    held.set(grab);
                    cx.new(|_| dragged.clone())
                }
            })
            // The dragged tab shows faded where it would land.
            .when(self.dragging_tab == Some(id), |half| half.opacity(0.35))
            // Half the row each, whatever is in them.
            .flex_1()
            .flex_basis(px(0.))
            .min_w_0()
            .overflow_hidden()
            .h_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(6.))
            .pr(px(3.))
            .rounded(px(8.))
            .text_color(color)
            .bg(rgba(if showing {
                colors().glass_hover
            } else {
                colors().glass
            }))
            .cursor_pointer()
            // With the pointer anywhere on the row, both are lit as they
            // are while they show.
            .when(!showing, |half| {
                half.group_hover(row.clone(), |style| {
                    style
                        .bg(rgba(colors().glass_hover))
                        .text_color(rgba(colors().text))
                })
            })
            .hover(|style| style.bg(rgba(colors().glass_active)))
            .on_click(cx.listener(move |this, _, window, cx| this.activate(id, window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event, _, cx| this.open_tab_menu(id, event, cx)),
            )
            .when(self.tab_menu_is_on(id), |half| {
                half.bg(rgba(colors().glass_active))
            })
            .child(match tab.webview.as_ref() {
                Some(page) if page.read(cx).is_loading() => {
                    Self::render_loading_mark(id, color.into())
                }
                _ => Self::render_tab_icon(tab, color.into()),
            })
            .child(div().flex_1().min_w_0().truncate().child(label))
            .children(self.render_audio_button(tab, cx))
            // The button only shows while the pointer is on its half, and
            // takes its room from the title: the half keeps its width.
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_tab = Some(id);
                } else if this.hovered_tab == Some(id) {
                    this.hovered_tab = None;
                }
                cx.notify();
            }))
            .children(close)
            // The same edge where the button is not.
            .when(!hovered, |half| half.child(div().flex_shrink_0().w(px(3.))))
    }

    /// Dev tool: lights a side up as if `dragged` were held over it, for a
    /// look at it with no pointer.
    pub(super) fn dev_split_drop(&mut self, side: &str, cx: &mut Context<Self>) {
        let dragged = self
            .tabs()
            .iter()
            .map(|tab| tab.id)
            .find(|id| !self.shows_tab(*id));
        self.dragging_tab = dragged;
        self.links.splits.dev_drag = true;
        self.links.splits.drop_since = Some(Instant::now());
        self.links.splits.drop = Some(match side {
            "left" => Side::Left,
            _ => Side::Right,
        });
        cx.notify();
    }

    /// The hole in the pages for that side to light up in, where a page is
    /// already there: the half of a split the dragged tab would take over.
    /// A lone page needs none. It moves aside instead, see `render_split`.
    pub(super) fn split_drop_spot(&self, radius: f32) -> Option<(Bounds<Pixels>, Pixels)> {
        // Or for the placeholder of a page that has just landed in one.
        if let Some(place) = self.arriving_place() {
            return Some((place, px(radius)));
        }
        self.pair_showing()?;
        self.drop_place().map(|(_, place)| (place, px(radius)))
    }

    /// Where the tab in hand learns that a row offers to split with it.
    pub(super) fn tab_joining(&self) -> Rc<Cell<bool>> {
        self.links.splits.joining.clone()
    }

    /// Where a drag puts down where in the tab the pointer took hold.
    pub(super) fn tab_grab(&self) -> Rc<Cell<Point<Pixels>>> {
        self.links.splits.grab.clone()
    }

    /// The preview of the tab in hand has moved: its top left is at `origin`.
    pub(super) fn follow_dragged_tab(&mut self, origin: Point<Pixels>, cx: &mut Context<Self>) {
        let (width, height) = super::DRAGGED_TAB_SIZE;
        let place = Bounds::new(origin, size(px(width), px(height)));
        // Only over the pages is there anything to redraw for it: in the
        // sidebar the tab is drawn as it is.
        let area = self.links.splits.area.get();
        let was = self.links.splits.in_hand.replace(place);
        let over_pages = |place: &Bounds<Pixels>| place.intersects(&area);
        if was != Some(place) && (over_pages(&place) || was.is_some_and(|was| over_pages(&was))) {
            cx.notify();
        }
    }

    /// The hole in the pages for the tab in hand to show in: gpui draws it,
    /// and so under a windowed page. A little wider than it is, as the hole
    /// follows a frame behind. None where it would cross one of `others`:
    /// two holes cancel where they meet, and there it shows as it is.
    pub(super) fn dragged_tab_spot(
        &self,
        others: &[(Bounds<Pixels>, Pixels)],
    ) -> Option<(Bounds<Pixels>, Pixels)> {
        const SLACK: f32 = 3.;
        self.dragging_tab?;
        let place = self.links.splits.in_hand?.dilate(px(SLACK));
        // Clear of the pages it needs none.
        if !place.intersects(&self.links.splits.area.get()) {
            return None;
        }
        if others.iter().any(|(other, _)| other.intersects(&place)) {
            return None;
        }
        Some((place, px(super::DRAGGED_TAB_RADIUS + SLACK)))
    }

    /// Where the pages are in the window, as last drawn.
    pub(super) fn page_area(&self) -> Bounds<Pixels> {
        self.links.splits.area.get()
    }

    /// What says where a dragged tab would go.
    fn render_drop_target(side: Side, radius: f32) -> gpui::Div {
        div()
            .rounded(px(radius))
            .border_1()
            .border_color(rgba(colors().stroke))
            .bg(rgba(colors().glass_active))
            .overflow_hidden()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .text_sm()
            .whitespace_nowrap()
            .text_color(rgba(colors().text))
            .child(icon("layout-columns", rgba(colors().text)))
            .child(match side {
                Side::Left => "Split on the left",
                Side::Right => "Split on the right",
            })
    }

    /// The page area: `page`, the active tab's, beside its other half if it
    /// has one, with the gap between them to drag. While a tab is dragged
    /// over a lone page, the page moves over to the half it would keep, and
    /// the other half says the tab would go there.
    pub(super) fn render_split(
        &mut self,
        page: AnyElement,
        radius: f32,
        overlay: Option<(Bounds<Pixels>, Pixels, f32)>,
        spots: Vec<(Bounds<Pixels>, Pixels)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Where the pages are, for the gap and for a tab dragged over them:
        // known once laid out.
        let area = self.links.splits.area.clone();
        let locate = canvas(move |bounds, _, _| area.set(bounds), |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full();
        let whole = div().relative().size_full();
        let drop = self.drop_place();
        let split = self.pair_showing().is_some();
        let Some((side, place)) = drop else {
            // A page that has just landed stays behind what stood in for
            // it until it has drawn.
            let area = self.links.splits.area.get();
            let placeholder = self.arriving_place().map(|place| {
                div()
                    .absolute()
                    .left(place.origin.x - area.origin.x)
                    .top(place.origin.y - area.origin.y)
                    .w(place.size.width)
                    .h(place.size.height)
                    .rounded(px(radius))
                    .border_1()
                    .border_color(rgba(colors().stroke))
                    .bg(rgba(colors().glass_active))
            });
            let pages = self.render_halves(page, radius, overlay, spots, cx);
            return whole
                .child(pages)
                .child(locate)
                .children(placeholder)
                .into_any_element();
        };
        if split {
            // Over the half of a split it would take the place of.
            let area = self.links.splits.area.get();
            let pages = self.render_halves(page, radius, overlay, spots, cx);
            let target = Self::render_drop_target(side, radius)
                .absolute()
                .left(place.origin.x - area.origin.x)
                .top(place.origin.y - area.origin.y)
                .w(place.size.width)
                .h(place.size.height);
            return whole
                .child(pages)
                .child(locate)
                .child(target)
                .into_any_element();
        }
        // Beside a lone page, which makes room for it: by the end the page
        // is where it would be with the tab let go.
        let since = self.links.splits.drop_since;
        let made = match since.and_then(|since| super::eased_since(since, MAKE_ROOM)) {
            Some(made) => {
                window.request_animation_frame();
                made
            }
            None => 1.,
        };
        let part = |share: f32| {
            div()
                .flex_grow(share)
                .flex_shrink(1.)
                .flex_basis(px(0.))
                .min_w_0()
                .h_full()
        };
        let room = part(0.5 * made).child(Self::render_drop_target(side, radius).size_full());
        let kept = part(1. - 0.5 * made).child(page);
        let gap = div().flex_shrink_0().w(px(PAGE_GAP * made)).h_full();
        let (left, right) = match side {
            Side::Left => (room, kept),
            Side::Right => (kept, room),
        };
        whole
            .child(div().flex().size_full().child(left).child(gap).child(right))
            .child(locate)
            .into_any_element()
    }

    fn render_halves(
        &mut self,
        page: AnyElement,
        radius: f32,
        overlay: Option<(Bounds<Pixels>, Pixels, f32)>,
        spots: Vec<(Bounds<Pixels>, Pixels)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(active) = self.active else {
            return page;
        };
        let Some((partner, webview)) = self.links.splits.shown.clone() else {
            return page;
        };
        let Some((pair, share, sliding)) = self.split_drawn(active, partner) else {
            return page;
        };
        webview.read(cx).set_overlay(overlay);
        // What reaches over the pages reaches over this half too.
        webview.read(cx).set_overlay_spots(spots);
        if webview.read(cx).corner_radius() != px(radius) {
            webview.update(cx, |webview, cx| {
                webview.set_corner_radius(px(radius));
                cx.notify();
            });
        }
        let other = self.render_page(webview, radius, cx).into_any_element();
        // Each has its share of what the gap leaves.
        let half = |page: AnyElement, share: f32| {
            div()
                .flex_grow(share)
                .flex_shrink(1.)
                .flex_basis(px(0.))
                .min_w_0()
                .h_full()
                .child(page)
        };
        let (left, right) = match pair.side(active) {
            Side::Left => (page, other),
            Side::Right => (other, page),
        };
        // The gap opens with the split: none of it beside a page that has
        // all of the width.
        if sliding {
            let open = (share.min(1. - share) / 0.1).clamp(0., 1.);
            return div()
                .flex()
                .size_full()
                .child(half(left, share))
                .child(div().flex_shrink_0().w(px(PAGE_GAP * open)).h_full())
                .child(half(right, 1. - share))
                .into_any_element();
        }
        let resizing = self.links.splits.resizing.is_some();
        let gap = div()
            .id("split-gap")
            .role(Role::Splitter)
            .aria_label("Resize Split View")
            .group("split-gap")
            .flex_shrink_0()
            .w(px(PAGE_GAP))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.start_split_resize(event, cx);
                }),
            )
            // A grip, lit while the pointer or the hand is on the gap.
            .child(
                div()
                    .w(px(2.))
                    .h(px(36.))
                    .rounded_full()
                    .bg(rgba(colors().text_faint))
                    .when(!resizing, |grip| {
                        grip.opacity(0.)
                            .group_hover("split-gap", |grip| grip.opacity(1.))
                    }),
            );
        div()
            .flex()
            .size_full()
            .child(half(left, pair.share))
            .child(gap)
            .child(half(right, 1. - pair.share))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_knows_its_halves() {
        let mut splits = Splits::default();
        splits.join(1, 2);
        assert_eq!(splits.partner(1), Some(2));
        assert_eq!(splits.partner(2), Some(1));
        assert_eq!(splits.partner(3), None);
        let pair = splits.pair(2).unwrap();
        assert_eq!(pair.side(2), Side::Right);
        assert_eq!(pair.side(1), Side::Left);
        assert!(splits.is_guest(2));
        assert!(!splits.is_guest(1));
    }

    #[test]
    fn a_tab_is_in_one_pair_at_a_time() {
        let mut splits = Splits::default();
        splits.join(1, 2);
        splits.join(2, 3);
        assert_eq!(splits.partner(1), None);
        assert_eq!(splits.partner(2), Some(3));
    }

    #[test]
    fn leaving_a_pair_ends_it_for_both() {
        let mut splits = Splits::default();
        splits.join(1, 2);
        splits.leave(2);
        assert_eq!(splits.partner(1), None);
    }

    #[test]
    fn moving_within_a_pair_keeps_both_showing() {
        let mut splits = Splits::default();
        splits.join(1, 2);
        assert!(splits.together(Some(1), 2));
        assert!(splits.together(Some(2), 1));
        assert!(!splits.together(Some(1), 3));
        assert!(!splits.together(None, 2));
    }

    #[test]
    fn the_gap_gives_each_page_its_share_within_limits() {
        // 1000 wide from 100, less the gap: the middle is half.
        let middle = 100. + (1000. - PAGE_GAP) / 2.;
        assert!((share_at(middle, 100., 1000.) - 0.5).abs() < 0.001);
        assert_eq!(share_at(0., 100., 1000.), MIN_SHARE);
        assert_eq!(share_at(5000., 100., 1000.), 1. - MIN_SHARE);
        assert_eq!(share_at(50., 0., 0.), 0.5);
    }

    #[test]
    fn the_halves_fill_the_area_around_the_gap() {
        let area = Bounds::new(point(px(100.), px(10.)), size(px(1006.), px(500.)));
        let (left, right) = halves(area, 0.25);
        assert_eq!(left.origin, area.origin);
        assert_eq!(left.size.width, px(250.));
        assert_eq!(right.origin.x, px(100. + 250. + PAGE_GAP));
        assert_eq!(right.right(), area.right());
    }

    #[test]
    fn a_tab_takes_the_half_of_the_page_it_is_over() {
        assert_eq!(drop_side(150., 100., 900.), Some(Side::Left));
        assert_eq!(drop_side(950., 100., 900.), Some(Side::Right));
        assert_eq!(drop_side(540., 100., 900.), Some(Side::Left));
        assert_eq!(drop_side(560., 100., 900.), Some(Side::Right));
        assert_eq!(drop_side(50., 100., 900.), None);
        assert_eq!(drop_side(1050., 100., 900.), None);
    }

    #[test]
    fn a_tab_dropped_beside_a_lone_page_splits_with_it() {
        let pair = after_drop(None, 1, 2, Side::Left).unwrap();
        assert_eq!((pair.left, pair.right, pair.host), (2, 1, 1));
        let pair = after_drop(None, 1, 2, Side::Right).unwrap();
        assert_eq!((pair.left, pair.right, pair.host), (1, 2, 1));
        // The page showing has nothing to split with but itself.
        assert_eq!(after_drop(None, 1, 1, Side::Left), None);
    }

    #[test]
    fn a_tab_dropped_on_a_split_takes_that_side_of_it() {
        let showing = Pair {
            share: 0.3,
            ..Pair::new(1, 2)
        };
        let pair = after_drop(Some(showing), 1, 3, Side::Left).unwrap();
        assert_eq!((pair.left, pair.right, pair.host), (3, 2, 2));
        assert_eq!(pair.share, 0.3);
        let pair = after_drop(Some(showing), 1, 3, Side::Right).unwrap();
        assert_eq!((pair.left, pair.right, pair.host), (1, 3, 1));
    }

    #[test]
    fn one_of_a_split_dropped_on_the_other_side_changes_places() {
        let showing = Pair::new(1, 2);
        let pair = after_drop(Some(showing), 1, 2, Side::Left).unwrap();
        assert_eq!((pair.left, pair.right, pair.host), (2, 1, 1));
        assert_eq!(after_drop(Some(showing), 1, 2, Side::Right), None);
    }

    #[test]
    fn a_row_has_room_beside_it_a_middle_to_join_and_a_far_end_to_pass() {
        // From above it comes in at the top.
        assert_eq!(row_zone(0.1, true, false), RowZone::Between);
        assert_eq!(row_zone(0.5, true, false), RowZone::Join);
        assert_eq!(row_zone(0.9, true, false), RowZone::Past);
        // From below it is the other way up.
        assert_eq!(row_zone(0.9, false, false), RowZone::Between);
        assert_eq!(row_zone(0.5, false, false), RowZone::Join);
        assert_eq!(row_zone(0.1, false, false), RowZone::Past);
    }

    #[test]
    fn a_row_that_has_offered_to_split_holds_on_a_little_longer() {
        assert_eq!(row_zone(0.2, true, false), RowZone::Between);
        assert_eq!(row_zone(0.2, true, true), RowZone::Join);
        assert_eq!(row_zone(0.75, true, false), RowZone::Past);
        assert_eq!(row_zone(0.75, true, true), RowZone::Join);
    }
}
