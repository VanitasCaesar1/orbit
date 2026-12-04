//! An agent's window: an ordinary browser window that belongs to an agent
//! outside Orbit (see `crate::agent` and `docs/agents.md`).
//!
//! It has one space of its own, Agents, with a profile of its own, so the
//! agent is signed in nowhere. It is not kept for the next launch, links
//! from other apps never land in it, and its pages are drawn by gpui, so
//! they go on drawing behind other windows.
//!
//! This is what the agent's tools do to the window. Reading a page and
//! acting in it is `crate::agent::page`, over DevTools.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use gpui::{
    div, prelude::*, px, rgba, size, svg, Animation, AnimationExt, AnyElement, Context, Entity,
    FontWeight, KeyDownEvent, MouseButton, ScrollHandle, SharedString, Task, Transformation,
    Window,
};
use gpui_cef::Webview;

use super::{profiles, BrowserWindow, Space, SpaceTheme, ThemeColor};
use crate::style::{
    colors, glass, icon, window_drag_handle, TITLEBAR_HEIGHT, TRAFFIC_LIGHTS_WIDTH,
};

/// The one color in an agent's window: the dot that says it is at work.
const AGENT: u32 = 0x34d399ff;
/// How big the agent's arrow is drawn, and where in that its tip is: the
/// drawing is 24 across with its tip at (5, 4).
const ARROW: f32 = 26.;
const ARROW_TIP: (f32, f32) = (5. * ARROW / 24., 4. * ARROW / 24.);
/// How wide the console is, beside the agent's page.
const CONSOLE: f32 = 300.;
/// What the console is set in.
const CONSOLE_FONT: &str = "Menlo";

/// The colors agents' arrows come in, bright enough to show on a light page
/// and on a dark one behind their white edge.
const ARROW_COLORS: [u32; 6] = [
    0x7c5cffff, 0xff4d8dff, 0x12b886ff, 0xff922bff, 0x339af0ff, 0xe64980ff,
];

/// The next of them: one after another, round and round.
fn next_arrow_color() -> u32 {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    ARROW_COLORS[NEXT.fetch_add(1, Ordering::Relaxed) % ARROW_COLORS.len()]
}

/// The color the console gives a call's first word, by what kind of thing
/// was asked: going somewhere, looking, doing, waiting.
fn tool_color(tool: &str) -> u32 {
    let (dark, light) = match tool {
        "open" | "navigate" | "tabs" | "close_tab" => (0x74c0fcff, 0x1c7ed6ff),
        "snapshot" | "read" | "screenshot" => (0xb197fcff, 0x7048e8ff),
        "wait" => (0xffd43bff, 0xe67700ff),
        "release" => (0xadb5bdff, 0x868e96ff),
        _ => (0x63e6beff, 0x0ca678ff),
    };
    match crate::style::is_dark() {
        true => dark,
        false => light,
    }
}

/// Eases out a little past the end and settles back, so the arrow arrives
/// as something thrown and caught, not as something on a rail.
fn ease_out_back(along: f32) -> f32 {
    const OVER: f32 = 1.4;
    let back = along - 1.;
    1. + (OVER + 1.) * back.powi(3) + OVER * back.powi(2)
}

/// How long the cursor takes to get to what it is about to click. The click
/// is sent as it arrives (`crate::agent::tools`).
pub(crate) const GLIDE: Duration = Duration::from_millis(420);
/// How long the ring it leaves there takes to spread and go.
const RIPPLE: Duration = Duration::from_millis(420);

/// How many calls the list keeps. The oldest go first.
const CALLS_KEPT: usize = 500;

/// One thing the agent asked Orbit to do, for the list beside its page.
struct Call {
    /// Counts the agent's calls, so one that ends can be found again.
    number: u64,
    /// What was asked, as a line of a console: `click e12`.
    asked: SharedString,
    answer: Answer,
    /// How long it took, once it has ended.
    took: Option<Duration>,
}

enum Answer {
    Waiting,
    /// What Orbit said back, cut to a line or two.
    Done(SharedString),
    /// Why it did not happen.
    Failed(SharedString),
}

/// What an agent's window knows of its agent.
pub(super) struct AgentMark {
    /// Who the agent says it is. Its own word: shown, never trusted.
    name: SharedString,
    /// What it is doing, in a few words, for the strip.
    doing: SharedString,
    state: AgentState,
    /// What the agent has asked the person, if it is waiting on an answer.
    asking: Option<Asking>,
    /// The color of its arrow: each agent's window has its own, so two at
    /// work are told apart at a glance.
    pub(super) color: u32,
    /// Set while the person has taken over, for what an agent's call does
    /// off the main thread: a long run of keys stops between two of them.
    taken: Arc<AtomicBool>,
    cursor: Option<Cursor>,
    /// Everything it has asked for, oldest first.
    calls: Vec<Call>,
    next_call: u64,
    /// Whether the list of them shows beside the page.
    shows_calls: bool,
    /// Counts its showings and hidings, so each slides on its own.
    console_slides: u64,
    calls_scroll: ScrollHandle,
    /// Saving where the window is, once it stops moving.
    saving_place: Option<Task<()>>,
    /// Its tabs, and which of them shows.
    pub(super) tabs: super::agent_tabs::AgentTabs,
}

/// The agent wants into one of the person's spaces that asks first.
struct Asking {
    /// Which space, by id, to take the question back if the space closes.
    space_id: u64,
    /// The space's name, and why the agent wants in, in its own words.
    space: SharedString,
    reason: SharedString,
    answer: Option<futures::channel::oneshot::Sender<Grant>>,
    /// When the card came up. Until it has been up a moment, a press on a
    /// button that lets the agent in is taken for one meant for whatever
    /// was there before, and does nothing (`meeting::allow_is_ready`).
    seen: Instant,
}

/// What the person says to an agent that wants into a space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    Once,
    Always,
    No,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentState {
    /// Connected, and free to act.
    Working,
    /// The person has taken the window over, with the button or Esc, and is
    /// using it. Every call is told so until they hand it back.
    TakenOver,
    /// It has disconnected. The window stays, to be looked at.
    Finished,
}

/// The agent's cursor over its page, in the page's own points.
#[derive(Clone, Copy)]
struct Cursor {
    /// The tab it is over: it shows only while that tab does.
    tab: u64,
    from: (f32, f32),
    to: (f32, f32),
    /// Counts its moves, so each is an animation of its own.
    moves: u64,
    /// Whether it clicks where it lands, and so leaves a ring there.
    clicks: bool,
}

/// A tab as an agent is told of it.
pub struct AgentTab {
    pub id: u64,
    /// Which of the person's spaces it is in, signed in as they are there:
    /// `None` in the Agents space.
    pub space: Option<String>,
    pub title: String,
    pub url: String,
    pub loading: bool,
    /// Whether the window shows it: what the person is looking at.
    pub showing: bool,
    /// Whether it is the agent's current tab, which calls that name no tab
    /// act on.
    pub current: bool,
}

/// Where an agent asked a tab to go.
pub enum Go<'a> {
    To(&'a str),
    Back,
    Forward,
    Reload,
}

impl BrowserWindow {
    pub(crate) fn is_agent(&self) -> bool {
        self.links.agent.is_some()
    }

    /// Keeps where the person moves or sizes an agent's window, for the
    /// next agent's to open there (`session::agent_place`). A drag sends
    /// every step, so it is saved once the window has stopped a moment.
    pub(super) fn watch_agent_place(window: &mut Window, cx: &mut Context<Self>) {
        cx.observe_window_bounds(window, |this, window, cx| {
            let placement = super::session::placement_of(window, cx);
            let Some(agent) = this.links.agent.as_mut() else {
                return;
            };
            agent.saving_place = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                crate::prefs::set_agent_window(&placement);
            }));
        })
        .detach();
    }

    /// Nothing of the person's shows in an agent's window: one space, with
    /// no pins and no favorites, in a color of its own.
    pub(super) fn become_agents(&mut self, name: String) {
        // No sidebar: the window is the agent's, and the strip over its
        // page says all there is to say.
        self.show_sidebar = false;
        self.links.agent = Some(AgentMark {
            name: name.into(),
            doing: "Starting".into(),
            state: AgentState::Working,
            asking: None,
            color: next_arrow_color(),
            taken: Arc::default(),
            cursor: None,
            calls: Vec::new(),
            next_call: 0,
            shows_calls: crate::prefs::agent_console(),
            console_slides: 0,
            calls_scroll: ScrollHandle::new(),
            saving_place: None,
            tabs: Default::default(),
        });
        self.spaces = vec![Space {
            id: crate::prefs::new_space_id(),
            name: "Agents".into(),
            icon: "rocket".into(),
            // No color of its own: the plainest a space can be.
            theme: SpaceTheme {
                colors: vec![ThemeColor {
                    hue: 0.,
                    saturation: 0.,
                }],
                intensity: 0.,
                grain: false,
            },
            tabs: Vec::new(),
            favorites: Vec::new(),
            last_active: None,
            pins_collapsed: false,
            folders: Vec::new(),
            profile: Some(profiles::AGENTS.into()),
        }];
        self.current = 0;
    }

    /// Opens `url` for the agent, in a new tab or in its current one, and
    /// says which tab that is. A new tab goes in the space the agent last
    /// went into, at the end of the row, and shows unless the person is
    /// looking at another.
    pub(crate) fn agent_open(
        &mut self,
        url: &str,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let home = self.agent_home();
        if let (false, Some(id)) = (new_tab, self.agent_tab_to_reuse()) {
            self.agent_go(id, Go::To(url), window, cx);
            return id;
        }
        let id = self.add_tab_in(home, url.to_string(), String::new(), "world", false);
        self.agent_tab_to_end(id);
        self.agent_row_check();
        self.agent_acts_on(id, window, cx);
        id
    }

    /// The tab `open` with `new_tab: false` goes in: the agent's current
    /// one, only if that is in the space it went into last. After
    /// `switch_space`, a page it opens is signed in as that space says,
    /// never as the space it left.
    pub(crate) fn agent_tab_to_reuse(&self) -> Option<u64> {
        let home = self.agent_home();
        self.agent_tab(None)
            .filter(|id| self.find_tab(*id).is_some_and(|(space, _)| space == home))
    }

    /// The window's tabs, in the row's order, from every space.
    pub(crate) fn agent_tabs(&self, cx: &Context<Self>) -> Vec<AgentTab> {
        self.agent_row()
            .into_iter()
            .map(|(space, tab)| AgentTab {
                id: tab.id,
                space: (space > 0).then(|| self.spaces[space].name.clone()),
                title: tab.title(cx),
                url: tab.url(cx),
                loading: tab
                    .webview
                    .as_ref()
                    .is_some_and(|page| page.read(cx).is_loading()),
                showing: self.active == Some(tab.id),
                current: self.agent_current() == Some(tab.id),
            })
            .collect()
    }

    /// The tab an agent means: the one it named, or its current one, the
    /// tab it opened or acted on last. Never just the one the person is
    /// looking at, which may be signed in as them somewhere the agent was
    /// not working: with no current tab, a call that names none has none.
    pub(crate) fn agent_tab(&self, tab: Option<u64>) -> Option<u64> {
        let id = tab.or_else(|| self.agent_current())?;
        self.agent_has(id).then_some(id)
    }

    /// The space one of the agent's tabs is in: `None` for the Agents
    /// space, else the person's space's id and name. `Err` if the tab is
    /// not in the window.
    pub(crate) fn agent_tab_space(&self, tab: u64) -> Result<Option<(u64, String)>, ()> {
        let (space, _) = self.find_tab(tab).ok_or(())?;
        Ok((space > 0).then(|| (self.spaces[space].id, self.spaces[space].name.clone())))
    }

    /// Where one of the agent's tabs is: what its tools check is on the web.
    pub(crate) fn agent_tab_address(&self, tab: u64, cx: &Context<Self>) -> Option<String> {
        let (space, index) = self.find_tab(tab)?;
        Some(self.spaces[space].tabs[index].url(cx))
    }

    /// A tab's page, loading it first if it has gone to sleep. The tab is
    /// the agent's current one from now on, and shows, unless the person is
    /// looking at another: then it is drawn under that one, out of sight,
    /// since a page that is not drawn does not paint.
    pub(crate) fn agent_page(
        &mut self,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Webview>> {
        if !self.agent_has(tab) {
            return None;
        }
        self.agent_acts_on(tab, window, cx)
    }

    pub(crate) fn agent_go(
        &mut self,
        tab: u64,
        go: Go,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(page) = self.agent_page(tab, window, cx) else {
            return false;
        };
        self.agent_cursor_goes();
        let page = page.read(cx);
        match go {
            Go::To(url) => page.load_url(url),
            Go::Back => page.go_back(),
            Go::Forward => page.go_forward(),
            Go::Reload => page.reload(),
        }
        true
    }

    pub(crate) fn agent_close(
        &mut self,
        tab: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.agent_has(tab) {
            return false;
        }
        self.agent_closing(super::agent_tabs::Closer::Agent, |this| {
            this.remove_tab(tab, window, cx)
        });
        self.agent_cursor_goes();
        true
    }

    // The person's spaces

    /// Which of the person's spaces the agent's new tabs go in, the one it
    /// last went into with `switch_space`: `None` for the Agents space.
    pub(crate) fn agent_space(&self) -> Option<(u64, String)> {
        match self.agent_home() {
            0 => None,
            home => Some((self.spaces[home].id, self.spaces[home].name.clone())),
        }
    }

    /// Moves the agent into one of the person's spaces, or back to the
    /// Agents space: the tabs it opens from now on go there, and load in that
    /// space's profile, signed in as the person is there. None of the space's
    /// own tabs or pins come along: the window has only what the agent
    /// opens. Its tabs so far stay in the row, in the spaces they were opened
    /// in, and the window keeps showing the one it shows: it takes on the
    /// new space's look when the agent opens a tab there.
    pub(crate) fn agent_enters(
        &mut self,
        space: Option<&crate::prefs::SavedSpace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = match space {
            None => 0,
            Some(saved) => match self.spaces.iter().position(|space| space.id == saved.id) {
                Some(index) => index,
                None => {
                    self.spaces.push(Space {
                        id: saved.id,
                        name: saved.name.clone(),
                        icon: saved.icon.clone(),
                        theme: saved.theme.clone(),
                        tabs: Vec::new(),
                        favorites: Vec::new(),
                        last_active: None,
                        pins_collapsed: false,
                        folders: Vec::new(),
                        profile: saved.profile.clone(),
                    });
                    self.spaces.len() - 1
                }
            },
        };
        let home = (index > 0).then(|| self.spaces[index].id);
        if let Some(agent) = &mut self.links.agent {
            agent.tabs.home = home;
        }
        // A window with nothing in it yet has nothing to keep showing.
        if self.agent_row().is_empty() && index != self.current {
            self.agent_cursor_goes();
            self.enter_space(index, None, window, cx);
        }
        self.agent_row_check();
        cx.notify();
    }

    /// One of the person's spaces is closed to this agent now: its tabs in
    /// it close, the space leaves the window's list, and the agent's new
    /// tabs go in the Agents space if they went there. Says what it did.
    pub(crate) fn agent_leaves_space(
        &mut self,
        space: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Left {
        // Never the Agents space, which is the first.
        let Some(index) = self
            .spaces
            .iter()
            .skip(1)
            .position(|kept| kept.id == space)
            .map(|index| index + 1)
        else {
            return Left::default();
        };
        let was_in = self.agent_home() == index;
        if was_in {
            if let Some(agent) = &mut self.links.agent {
                agent.tabs.home = None;
            }
        }
        if self.current == index {
            self.agent_cursor_goes();
            self.enter_space(0, None, window, cx);
        }
        let closing: Vec<u64> = self.spaces[index]
            .tabs
            .iter()
            .chain(&self.spaces[index].favorites)
            .map(|tab| tab.id)
            .collect();
        let closed_tabs = !closing.is_empty();
        self.agent_closing(super::agent_tabs::Closer::Agent, |this| {
            for tab in closing {
                this.remove_tab(tab, window, cx);
            }
        });
        // Gone from the list too, so that nothing, not even a shortcut
        // pressed in the window, takes it back there.
        if self.current != index {
            self.spaces.remove(index);
            if self.current > index {
                self.current -= 1;
            }
        }
        self.agent_row_check();
        cx.notify();
        Left {
            home: was_in,
            closed_tabs,
        }
    }
}

/// What [`BrowserWindow::agent_leaves_space`] did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Left {
    /// The agent's new tabs went in that space; now they go in Agents.
    pub(crate) home: bool,
    /// It had tabs there, which are closed.
    pub(crate) closed_tabs: bool,
}

impl BrowserWindow {
    /// Asks the person, in the agent's window, whether the agent may go into
    /// a space. What they press comes back on the channel; a question that
    /// is replaced or dropped answers nothing, which is a no.
    pub(crate) fn agent_asks(
        &mut self,
        space_id: u64,
        space: String,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<futures::channel::oneshot::Receiver<Grant>> {
        // A question for the person is the one thing an agent's window
        // comes forward for: behind theirs, or behind another app, it would
        // wait unseen while the agent waits on it. So Orbit comes to the
        // front with this window on top, as a call or a timer would.
        cx.activate(true);
        window.activate_window();
        let agent = self.links.agent.as_mut()?;
        let (answer, heard) = futures::channel::oneshot::channel();
        agent.asking = Some(Asking {
            space_id,
            space: space.into(),
            reason: reason.into(),
            answer: Some(answer),
            seen: Instant::now(),
        });
        cx.notify();
        Some(heard)
    }

    /// The space a question is about was closed to agents while it was up:
    /// the answer is no, whatever might have been pressed.
    pub(crate) fn agent_withdraws_question(&mut self, space: u64, cx: &mut Context<Self>) {
        let asks_it = self
            .links
            .agent
            .as_ref()
            .and_then(|agent| agent.asking.as_ref())
            .is_some_and(|asking| asking.space_id == space);
        if asks_it {
            self.agent_is_told(Grant::No, cx);
        }
    }

    fn agent_is_told(&mut self, grant: Grant, cx: &mut Context<Self>) {
        // A yes only once the card has been up long enough to have been
        // read: a click meant for the page under it lands on nothing.
        let ready = self
            .links
            .agent
            .as_ref()
            .and_then(|agent| agent.asking.as_ref())
            .is_some_and(|asking| {
                super::meeting::allow_is_ready(Some(asking.seen), Instant::now())
            });
        if grant != Grant::No && !ready {
            return;
        }
        let asking = self
            .links
            .agent
            .as_mut()
            .and_then(|agent| agent.asking.take());
        if let Some(answer) = asking.and_then(|mut asking| asking.answer.take()) {
            answer.send(grant).ok();
        }
        cx.notify();
    }

    /// The question an agent is waiting on, as a card over the top of its
    /// page: which space it wants into and why, and three answers.
    pub(super) fn render_agent_question(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agent = self.links.agent.as_ref()?;
        let asking = agent.asking.as_ref()?;
        let answer = |id: &'static str, label: &'static str, grant: Grant, strong: bool| {
            let button = match strong {
                true => div()
                    .bg(rgba(colors().accent))
                    .text_color(rgba(colors().on_accent)),
                false => glass(div()).text_color(rgba(colors().text)),
            };
            button
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .h(px(30.))
                .px(px(12.))
                .rounded(px(10.))
                .text_sm()
                .cursor_pointer()
                .hover(|button| button.opacity(0.85))
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.agent_is_told(grant, cx)
                    }),
                )
        };
        // Solid, where glass would let the page's own words through under
        // a question that has to be read.
        let card = crate::style::floating_glass()
            .bg(rgba(colors().menu))
            .w(px(440.))
            .p_4()
            .rounded(px(14.))
            .flex()
            .flex_col()
            .gap_2()
            .occlude()
            .child(div().font_weight(FontWeight::MEDIUM).child(format!(
                "{} wants to use your {} space",
                agent.name, asking.space
            )))
            .when(!asking.reason.is_empty(), |card| {
                card.child(
                    div()
                        .text_sm()
                        .text_color(rgba(colors().text_dim))
                        .child(format!("It says: \u{201c}{}\u{201d}", asking.reason)),
                )
            })
            .child(
                div()
                    .text_sm()
                    .text_color(rgba(colors().text_dim))
                    .child("There it is signed in as you are, on every site you are signed in to."),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    // Always allow, which lasts, is the plainest of the
                    // three, and the furthest from where the eye lands.
                    .child(answer(
                        "agent-grant-always",
                        "Always allow",
                        Grant::Always,
                        false,
                    ))
                    .child(answer(
                        "agent-grant-no",
                        "Don\u{2019}t allow",
                        Grant::No,
                        false,
                    ))
                    .child(answer("agent-grant-once", "Allow once", Grant::Once, true)),
            );
        Some(
            div()
                .absolute()
                // Under the strip, over the page.
                .top(px(TITLEBAR_HEIGHT + 16.))
                .left_0()
                .w_full()
                .flex()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }

    // What the person sees of the agent

    /// Says in the strip what the agent is doing.
    pub(crate) fn agent_does(&mut self, doing: impl Into<SharedString>, cx: &mut Context<Self>) {
        if let Some(agent) = &mut self.links.agent {
            agent.doing = doing.into();
            cx.notify();
        }
    }

    /// Puts a call the agent has just made in the list beside its page, and
    /// says what to call it by when it ends.
    pub(crate) fn agent_asked(
        &mut self,
        asked: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let agent = self.links.agent.as_mut()?;
        let number = agent.next_call;
        agent.next_call += 1;
        agent.calls.push(Call {
            number,
            asked: asked.into(),
            answer: Answer::Waiting,
            took: None,
        });
        let over = agent.calls.len().saturating_sub(CALLS_KEPT);
        agent.calls.drain(..over);
        agent.calls_scroll.scroll_to_bottom();
        cx.notify();
        Some(number)
    }

    /// Says how a call in the list came out.
    pub(crate) fn agent_answered(
        &mut self,
        number: u64,
        answer: Result<SharedString, SharedString>,
        took: Duration,
        cx: &mut Context<Self>,
    ) {
        let Some(agent) = self.links.agent.as_mut() else {
            return;
        };
        if let Some(call) = agent.calls.iter_mut().find(|call| call.number == number) {
            call.answer = match answer {
                Ok(said) => Answer::Done(said),
                Err(why) => Answer::Failed(why),
            };
            call.took = Some(took);
            agent.calls_scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    fn agent_toggle_calls(&mut self, cx: &mut Context<Self>) {
        if let Some(agent) = &mut self.links.agent {
            agent.shows_calls = !agent.shows_calls;
            agent.console_slides += 1;
            // Remembered, for this window's next launch and for the next
            // agent's window.
            crate::prefs::set_agent_console(agent.shows_calls);
            cx.notify();
        }
    }

    /// The dot that says whether the agent is at work, and what it is doing.
    fn agent_status(agent: &AgentMark) -> (u32, SharedString) {
        match agent.state {
            AgentState::Working => (AGENT, agent.doing.clone()),
            AgentState::TakenOver => (colors().text_faint, "Yours".into()),
            AgentState::Finished => (colors().text_faint, "Finished".into()),
        }
    }

    /// The one thing to press, for the state the agent is in: Stop, "Let it
    /// go on", or "Open in my window". A press on it is not a drag of the
    /// window.
    fn agent_button(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let agent = self.links.agent.as_ref()?;
        // A word on glass, the height of the address.
        let button = |id: &'static str, label: &'static str| {
            glass(div())
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .h(px(30.))
                .px(px(12.))
                .rounded(px(10.))
                .text_sm()
                .text_color(rgba(colors().text))
                .cursor_pointer()
                .hover(|button| button.bg(rgba(colors().glass_hover)))
                .active(|button| button.bg(rgba(colors().glass_active)))
                .child(label)
        };
        Some(match agent.state {
            AgentState::Working => button("agent-stop", "Take over").on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.agent_stop(cx)
                }),
            ),
            AgentState::TakenOver => button("agent-resume", "Hand back").on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.agent_resume(cx);
                    this.agent_follows_again(window, cx);
                }),
            ),
            AgentState::Finished => button("agent-keep", "Open in my window").on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.agent_page_to_person(cx)
                }),
            ),
        })
    }

    /// Where the agent is, as the sidebar of any window shows an address,
    /// but only to be read.
    fn agent_address(&self, cx: &mut Context<Self>) -> gpui::Div {
        let address = self.active_tab().map(|tab| tab.url(cx));
        let site = address.as_deref().map(crate::url::display_host);
        let site = site.filter(|site| !site.is_empty());
        let plain = address
            .as_deref()
            .is_some_and(|address| address.starts_with("http://"));
        let (mark, shown, color) = match site {
            Some(site) if plain => ("alert-triangle", site, colors().text_dim),
            Some(site) => ("lock", site, colors().text_dim),
            None => ("world", "No page yet".to_string(), colors().text_faint),
        };
        glass(div())
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(10.))
            .child(icon(mark, rgba(colors().text_faint)))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(14.))
                    .text_color(rgba(color))
                    .child(shown),
            )
    }

    /// What the agent has asked for, as a console's log, down the right of
    /// its window: a line for each call, what came back under it, and how
    /// long it took, the latest at the bottom. It lies on the window's glass.
    pub(super) fn render_agent_console(&self) -> Option<AnyElement> {
        let agent = self.links.agent.as_ref()?;
        let lines = agent.calls.iter().map(|call| {
            let (mark, mark_color, answer, failed) = match &call.answer {
                Answer::Waiting => ("…", colors().text_faint, SharedString::default(), false),
                Answer::Done(said) => ("›", colors().text_faint, said.clone(), false),
                Answer::Failed(why) => ("×", colors().danger, why.clone(), true),
            };
            let took = call.took.map(|took| match took.as_secs_f32() {
                seconds if seconds < 1. => format!("{}ms", took.as_millis()),
                seconds => format!("{seconds:.1}s"),
            });
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .w(px(8.))
                                .text_color(rgba(mark_color))
                                .child(mark),
                        )
                        .child({
                            // The tool in its color, and what it was given
                            // after it.
                            let (tool, given) = match call.asked.split_once(' ') {
                                Some((tool, given)) => (tool.to_string(), given.to_string()),
                                None => (call.asked.to_string(), String::new()),
                            };
                            let tool_shade = match failed {
                                true => colors().danger,
                                false => tool_color(&tool),
                            };
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_none()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgba(tool_shade))
                                        .child(tool),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_color(rgba(match failed {
                                            true => colors().danger,
                                            false => colors().text,
                                        }))
                                        .child(given),
                                )
                        })
                        .children(took.map(|took| {
                            div()
                                .flex_none()
                                .text_color(rgba(colors().text_faint))
                                .child(took)
                        })),
                )
                .when(!answer.is_empty(), |line| {
                    line.child(
                        div()
                            .pl(px(14.))
                            .line_clamp(3)
                            .text_color(rgba(match failed {
                                true => colors().danger,
                                false => colors().text_dim,
                            }))
                            .child(answer),
                    )
                })
        });
        let waiting = agent.calls.is_empty().then(|| {
            div()
                .text_color(rgba(colors().text_faint))
                .child("waiting for the agent's first call")
        });
        let console = div()
            .id("agent-console")
            .w(px(CONSOLE))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&agent.calls_scroll)
            .px(px(8.))
            .pb(px(4.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .font_family(CONSOLE_FONT)
            .text_size(px(11.5))
            .line_height(px(16.))
            .children(waiting)
            .children(lines);
        // It slides in and out as a sidebar does, the page making room as it
        // comes: what is in it keeps its width, and less or more of it shows.
        // The gap to the page is the one a sidebar keeps.
        let whole = CONSOLE + super::PAGE_GAP;
        let (shown, slides) = (agent.shows_calls, agent.console_slides);
        let room = div()
            .flex_none()
            .h_full()
            .overflow_hidden()
            .flex()
            .justify_end()
            .child(console);
        // As it was when the window opened, there is nothing to slide from.
        if slides == 0 {
            let width = match shown {
                true => whole,
                false => 0.,
            };
            return Some(room.w(px(width)).into_any_element());
        }
        Some(
            room.with_animation(
                ("agent-console-slide", slides),
                Animation::new(super::SIDEBAR_SLIDE).with_easing(super::ease_out_cubic),
                move |room, along| {
                    let out = match shown {
                        true => along,
                        false => 1. - along,
                    };
                    room.w(px(whole * out))
                },
            )
            .into_any_element(),
        )
    }

    /// Whether the person has taken the window over from the agent.
    /// Whether the person has taken over, readable off the main thread.
    pub(crate) fn agent_taken(&self) -> Arc<AtomicBool> {
        self.links
            .agent
            .as_ref()
            .map(|agent| agent.taken.clone())
            .unwrap_or_default()
    }

    pub(crate) fn agent_is_paused(&self) -> bool {
        self.links
            .agent
            .as_ref()
            .is_some_and(|agent| agent.state == AgentState::TakenOver)
    }

    /// Dev tool: ORBIT_DEV_AGENT_STOP=<seconds> presses Stop in an agent's
    /// window that long after it opens, and ORBIT_DEV_AGENT_RESUME=<seconds>
    /// lets it go on that long after that: for trying Stop with no pointer.
    pub(super) fn dev_stop_agent(&mut self, cx: &mut Context<Self>) {
        let seconds = |name: &str| {
            crate::dev::var(name)
                .ok()
                .and_then(|seconds| seconds.parse::<f32>().ok())
                .map(Duration::from_secs_f32)
        };
        // ORBIT_DEV_AGENT_CONSOLE=<seconds> slides the console away that
        // long after the window opens, and back that long after that.
        if let Some(wait) = seconds("ORBIT_DEV_AGENT_CONSOLE") {
            cx.spawn(async move |this, cx| {
                for _ in 0..2 {
                    cx.background_executor().timer(wait).await;
                    this.update(cx, |this, cx| this.agent_toggle_calls(cx)).ok();
                }
            })
            .detach();
        }
        let Some(stop) = seconds("ORBIT_DEV_AGENT_STOP") else {
            return;
        };
        let resume = seconds("ORBIT_DEV_AGENT_RESUME");
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(stop).await;
            this.update(cx, |this, cx| this.agent_stop(cx)).ok();
            if let Some(resume) = resume {
                cx.background_executor().timer(resume).await;
                this.update(cx, |this, cx| this.agent_resume(cx)).ok();
            }
        })
        .detach();
    }

    /// Take over, or Esc: the window is the person's until they hand it
    /// back, and the agent's calls are told so.
    fn agent_stop(&mut self, cx: &mut Context<Self>) {
        if let Some(agent) = &mut self.links.agent {
            if agent.state == AgentState::Working {
                agent.state = AgentState::TakenOver;
                agent.taken.store(true, Ordering::SeqCst);
                agent.cursor = None;
                cx.notify();
            }
        }
    }

    /// The person hands the window back to the agent.
    fn agent_resume(&mut self, cx: &mut Context<Self>) {
        if let Some(agent) = &mut self.links.agent {
            if agent.state == AgentState::TakenOver {
                agent.state = AgentState::Working;
                agent.taken.store(false, Ordering::SeqCst);
                agent.doing = "Idle".into();
                cx.notify();
            }
        }
    }

    /// The agent has disconnected, or agents were turned off. Its window
    /// stays as it left it, without a question it can no longer wait for.
    pub(crate) fn agent_left(&mut self, cx: &mut Context<Self>) {
        if let Some(agent) = &mut self.links.agent {
            agent.state = AgentState::Finished;
            agent.cursor = None;
            agent.asking = None;
            cx.notify();
        }
    }

    /// The cursor was over a page that is no longer the one showing.
    pub(super) fn agent_cursor_goes(&mut self) {
        if let Some(agent) = &mut self.links.agent {
            agent.cursor = None;
        }
    }

    /// Sends the cursor to a point of the page, where the agent is about to
    /// click or type. It gets there in [`GLIDE`].
    pub(crate) fn agent_points(
        &mut self,
        tab: u64,
        x: f64,
        y: f64,
        clicks: bool,
        cx: &mut Context<Self>,
    ) {
        let shows = self.active == Some(tab);
        let Some(agent) = &mut self.links.agent else {
            return;
        };
        // Over a tab out of sight there is nothing to point at.
        if !shows {
            agent.cursor = None;
            cx.notify();
            return;
        }
        let to = (x as f32, y as f32);
        // Its first move comes in from the page's top left corner.
        let (from, moves) = agent
            .cursor
            .map_or(((24., 24.), 0), |cursor| (cursor.to, cursor.moves + 1));
        agent.cursor = Some(Cursor {
            tab,
            from,
            to,
            moves,
            clicks,
        });
        cx.notify();
    }

    /// Esc in an agent's window takes it over from the agent, before the
    /// page hears the key.
    pub(super) fn agent_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if !self.agent_is_working() {
            return;
        }
        let held = event.keystroke.modifiers;
        if !held.modified() && event.keystroke.key == "escape" {
            self.agent_stop(cx);
            cx.stop_propagation();
            return;
        }
        // While the agent has the window, what the person types does not
        // reach its page: two hands on one page would undo each other.
        // The browser's own shortcuts, which have Command or Control in
        // them, still go where they go.
        if !held.platform && !held.control {
            cx.stop_propagation();
            self.agent_says_take_over(cx);
        }
    }

    /// The person tried to use the page while the agent has it.
    fn agent_says_take_over(&mut self, cx: &mut Context<Self>) {
        self.show_toast("Take over to use this window", cx);
    }

    /// Over an agent's page while the agent has the window: takes every
    /// click, press and scroll, so the page is the agent's alone until the
    /// person takes over. A press on it says how.
    pub(super) fn render_agent_guard(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.agent_is_working() {
            return None;
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.agent_says_take_over(cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| this.agent_says_take_over(cx)),
                )
                .into_any_element(),
        )
    }

    pub(super) fn agent_is_working(&self) -> bool {
        self.links
            .agent
            .as_ref()
            .is_some_and(|agent| agent.state == AgentState::Working)
    }

    /// The strip over an agent's page and console: the window's own
    /// buttons, who the agent is and what it is doing, where it is, the
    /// button that shows and hides the console, and Stop. It lies on the
    /// window's glass and drags the window, as the strip over a sidebar does.
    pub(super) fn render_agent_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agent = self.links.agent.as_ref()?;
        let (dot, doing) = Self::agent_status(agent);
        // The space of the page showing, which is what it is signed in as:
        // not where the agent's next tab goes, which can be another.
        let in_space = self
            .active
            .and_then(|tab| self.agent_tab_space(tab).ok().flatten())
            .map(|(_, name)| name);
        // Three things, each in its place: who and where on the left, the
        // address in the middle, and on the right what it is doing and what
        // the person can do about it.
        let who = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(7.))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .child(agent.name.clone()),
            )
            // In one of the person's spaces: said after its name, since it
            // is them it is signed in as.
            .when_some(in_space, |who, space| {
                who.child(
                    div()
                        .flex_none()
                        .text_color(rgba(colors().text_faint))
                        .child("in"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(rgba(colors().text_dim))
                        .child(space),
                )
            });
        let status = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(div().flex_none().size(px(6.)).rounded_full().bg(rgba(dot)))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(rgba(colors().text_dim))
                    .child(doing),
            );
        let console = self.icon_button("agent-console-toggle", "code", true, cx, |this, _, cx| {
            this.agent_toggle_calls(cx)
        });
        let strip = div()
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .gap_3()
            // Room for the window's own three buttons and a breath after
            // them, less the margin this strip is already in from.
            .pl(px(TRAFFIC_LIGHTS_WIDTH - super::PAGE_MARGIN + 14.))
            .text_sm()
            .on_mouse_down(MouseButton::Left, window_drag_handle)
            .child(who)
            .child(self.agent_address(cx).flex_none().max_w(px(340.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(10.))
                    .child(status)
                    .child(console)
                    .children(self.agent_button(cx)),
            );
        Some(strip.into_any_element())
    }

    /// Opens what a finished agent left showing in the person's own window,
    /// in front, as a tab of theirs: loaded again there, signed in as they
    /// are and not as the agent was.
    fn agent_page_to_person(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self.active_tab().map(|tab| tab.url(cx)) else {
            return;
        };
        cx.defer(move |cx| super::open_urls(vec![url], cx));
    }

    /// The agent's cursor, over its page. It takes no clicks: the pointer
    /// goes through it to the page.
    pub(super) fn render_agent_cursor(&self) -> Option<AnyElement> {
        let agent = self.links.agent.as_ref()?;
        let cursor = agent
            .cursor
            .filter(|cursor| self.active == Some(cursor.tab))?;
        let whole = GLIDE + RIPPLE;
        let glide = GLIDE.as_secs_f32() / whole.as_secs_f32();
        // An arrow of the agent's own: not the system's, so nobody takes it
        // for their pointer. Dark with a light edge, to show on any page.
        // Two drawings, since an icon here is one color: the edge, and the
        // arrow on top of it. It dips as it clicks, and breathes while it
        // rests, so it reads as something at work.
        let clicks = cursor.clicks;
        let color = agent.color;
        let layer = move |name: &str, color: u32| {
            svg()
                .path(SharedString::from(format!("icons/{name}.svg")))
                .absolute()
                .top_0()
                .left_0()
                .size(px(ARROW))
                .text_color(rgba(color))
                .with_animation(
                    gpui::ElementId::NamedInteger(
                        format!("agent-press-{name}").into(),
                        cursor.moves,
                    ),
                    Animation::new(whole),
                    move |arrow, delta| {
                        // Down as it lands, and back up.
                        let landed = ((delta - glide) / (1. - glide)).clamp(0., 1.);
                        let dip = match clicks && delta >= glide {
                            true => 0.22 * (1. - (2. * landed - 1.).abs()),
                            false => 0.,
                        };
                        arrow.with_transformation(Transformation::scale(size(1. - dip, 1. - dip)))
                    },
                )
        };
        let arrow = div()
            .absolute()
            .size(px(ARROW))
            .child(layer("cursor-edge", 0xffffffff))
            .child(layer("cursor", color))
            .with_animation(
                "agent-breath",
                Animation::new(Duration::from_millis(1800))
                    .repeat()
                    .with_easing(gpui::ease_in_out),
                |arrow, delta| {
                    // Up and down a couple of points, there and back.
                    let lift = 1. - (2. * delta - 1.).abs();
                    arrow.top(px(-2. * lift))
                },
            );
        let pointer = div()
            .absolute()
            .size(px(ARROW))
            .child(arrow)
            .with_animation(
                ("agent-cursor", cursor.moves),
                Animation::new(whole),
                move |pointer, delta| {
                    let along = ease_out_back((delta / glide).min(1.));
                    let x = cursor.from.0 + (cursor.to.0 - cursor.from.0) * along;
                    let y = cursor.from.1 + (cursor.to.1 - cursor.from.1) * along;
                    // The arrow's tip is the point.
                    pointer.left(px(x - ARROW_TIP.0)).top(px(y - ARROW_TIP.1))
                },
            );
        let ring = cursor.clicks.then(|| {
            div()
                .absolute()
                .rounded_full()
                .border_2()
                .border_color(rgba(color))
                .with_animation(
                    ("agent-ring", cursor.moves),
                    Animation::new(whole),
                    move |ring, delta| {
                        // Nothing until the cursor is there, then out and away.
                        let spread = ((delta - glide) / (1. - glide)).clamp(0., 1.);
                        let radius = 4. + 14. * spread;
                        let shown = if delta < glide {
                            0.
                        } else {
                            0.7 * (1. - spread)
                        };
                        ring.left(px(cursor.to.0 - radius))
                            .top(px(cursor.to.1 - radius))
                            .size(px(radius * 2.))
                            .opacity(shown)
                    },
                )
        });
        Some(
            div()
                .absolute()
                .inset_0()
                .children(ring)
                .child(pointer)
                .into_any_element(),
        )
    }
}
