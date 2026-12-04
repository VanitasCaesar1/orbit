//! What each of an agent's tools does: the window's part on the main thread,
//! the page's part ([`super::page`]) off it, and the answer the agent reads.
//!
//! A tool takes as long as its page does, so each call runs as a task of its
//! own and answers when it is done.

use std::{collections::HashMap, time::Duration};

use gpui::{App, AsyncApp, WindowHandle};
use orbit_agent::protocol::{code, Error, Request};
use serde_json::{json, Value};

use super::{
    page::{Page, Trouble, Wait},
    snapshot::Snapshot,
    Agents, Live,
};
use crate::browser::{agent_tabs::Closer, BrowserWindow, Go, WindowStart};

/// How long a page that was just opened gets to give its DevTools target.
const TARGET_TRIES: u32 = 80;
const TARGET_WAIT: Duration = Duration::from_millis(100);
/// How long `open` and `navigate` wait for the page to load before
/// answering. Past it they answer anyway, and say it is still loading.
const LOAD: Duration = Duration::from_secs(15);
/// How long `snapshot` waits for a page that is still loading.
const SNAPSHOT_LOAD: Duration = Duration::from_secs(5);
/// How long a click or a key that sent the page somewhere else waits for
/// the new page.
const FOLLOW: Duration = Duration::from_secs(10);
/// After a click or a key, a moment for the page to react before the agent
/// looks again.
const SETTLE: Duration = Duration::from_millis(250);

/// The refs of an agent's latest snapshot of a tab.
pub struct TabRefs {
    /// The document they are into (`Page::document`).
    document: String,
    /// Each ref's element, and what to call it.
    nodes: HashMap<String, (i64, String)>,
}

/// Runs `request`, one of the tools that takes a window, and answers it.
pub fn start(connection: u64, request: Request, cx: &mut App) {
    let releases = request.method == "release";
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        super::renew_calls(agent);
    }
    // Listing tabs and saying it is done touch no page: a call called off
    // earlier is no reason to refuse them.
    let checked = match request.method.as_str() {
        "tabs" | "release" => {
            refuse_if_stopped(connection, cx).and_then(|()| super::check_space(connection, cx))
        }
        _ => may_act(connection, cx).map(|_| ()),
    };
    if let Err(stopped) = checked {
        super::reply(connection, request.id, Err(stopped), cx);
        return;
    }
    // Any call but `release` is a new task: from now on, closing its window
    // stops it again. Counted, so that a close while any call is on the way
    // stops it whatever came last.
    // `release` does nothing on the way, so it is not counted: a call
    // after it, before it has answered, still finds none on the way.
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        agent.released = releases;
        if !releases {
            agent.in_flight += 1;
        }
    }
    says(connection, doing(&request.method), cx);
    let asked = asked(&request.method, &request.params);
    let listed = lists(connection, &asked, cx);
    let began = std::time::Instant::now();
    cx.spawn(async move |cx| {
        let outcome = run(connection, &request.method, &request.params, cx).await;
        cx.update(|cx| {
            if done(connection, releases, cx) {
                says(connection, "Idle", cx);
            }
            // The first call is what opens the window, so it is listed
            // only now.
            let listed = listed.or_else(|| lists(connection, &asked, cx));
            answers(connection, listed, &outcome, began.elapsed(), cx);
            super::reply(connection, request.id, outcome, cx)
        });
    })
    .detach();
}

/// One of an agent's calls is answered. Says whether that was the last on
/// the way, and if so, the tabs it worked in out of sight stop being drawn.
///
/// A window found closed here was closed while this call was on the way:
/// that stops the agent, as during any task, unless the call was `release`
/// and nothing else was on the way. Settled now, when it happened, not when
/// a later call finds the window gone.
fn done(connection: u64, releases: bool, cx: &mut App) -> bool {
    let (window, idle) = {
        let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) else {
            return true;
        };
        if !releases {
            agent.in_flight = agent.in_flight.saturating_sub(1);
        }
        (agent.window, agent.in_flight == 0)
    };
    let open = window.is_some_and(|window| {
        window
            .update(cx, |this, _, cx| {
                if idle {
                    this.agent_calls_done(cx);
                }
            })
            .is_ok()
    });
    let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) else {
        return true;
    };
    if window.is_some() && !open && !(releases && agent.in_flight == 0) {
        agent.stopped = true;
    }
    super::renew_calls(agent);
    agent.in_flight == 0
}

/// A call as the console in the agent's window shows it: the tool, and what
/// it was given.
fn asked(method: &str, params: &Value) -> String {
    let given = |key: &str| params.get(key).and_then(Value::as_str);
    let short = |text: &str| {
        let line: String = text.chars().take(70).collect();
        match line.len() < text.len() {
            true => format!("{line}…"),
            false => line,
        }
    };
    let mut parts = vec![method.to_string()];
    if let Some(url) = given("url") {
        // An address without what everyone's has.
        let bare = url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        parts.push(short(bare.trim_end_matches('/')));
    }
    for key in [
        "action",
        "space",
        "tab",
        "ref",
        "key",
        "direction",
        "for",
        "selector",
    ] {
        if let Some(value) = given(key) {
            parts.push(short(value));
        }
    }
    for key in ["text", "value"] {
        if let Some(text) = given(key) {
            parts.push(format!("\"{}\"", short(text)));
        }
    }
    if let Some(values) = params.get("values").and_then(Value::as_array) {
        let values: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
        parts.push(short(&values.join(", ")));
    }
    parts.join(" ")
}

/// Puts a call in the list in the agent's window, if it has one yet.
fn lists(connection: u64, asked: &str, cx: &mut App) -> Option<u64> {
    let window = cx.global::<Agents>().agents.get(&connection)?.window?;
    window
        .update(cx, |this, _, cx| this.agent_asked(asked.to_string(), cx))
        .ok()
        .flatten()
}

/// Says in the list how a call came out: the first lines of the answer.
fn answers(
    connection: u64,
    listed: Option<u64>,
    outcome: &Result<Value, Error>,
    took: Duration,
    cx: &mut App,
) {
    let Some(listed) = listed else {
        return;
    };
    let window = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .and_then(|agent| agent.window);
    let Some(window) = window else {
        return;
    };
    let gist = |text: &str| -> gpui::SharedString {
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let mut shown: String = lines.iter().take(2).copied().collect::<Vec<_>>().join("\n");
        shown = shown.chars().take(160).collect();
        if lines.len() > 2 {
            shown.push_str(&format!("\n… {} more lines", lines.len() - 2));
        }
        shown.into()
    };
    let answer = match outcome {
        Ok(value) => Ok(gist(
            value.get("text").and_then(Value::as_str).unwrap_or("Done."),
        )),
        Err(error) => Err(gist(&error.message)),
    };
    window
        .update(cx, |this, _, cx| {
            this.agent_answered(listed, answer, took, cx)
        })
        .ok();
}

/// What an agent is told that is no longer on the list: it disconnected, or
/// the person turned agents off, which hangs up on every agent.
pub(super) fn gone() -> Error {
    Error::new(
        code::STOPPED,
        "You are no longer connected: the person turned agents off, or your connection \
         ended. Tell them you have stopped.",
    )
}

/// Whether an agent may act now, checked as each call starts, as it finds
/// its page, and again after any wait, right before anything is done to a
/// page: it is still connected, its window is its own, and the space it is
/// in still lets it in. The [`Live`] it gives is checked once more on the
/// way to the page.
fn may_act(connection: u64, cx: &mut App) -> Result<Live, Error> {
    refuse_if_stopped(connection, cx)?;
    super::check_space(connection, cx)?;
    let agent = cx.global::<Agents>().agents.get(&connection);
    let live = agent.map(|agent| agent.live.clone()).ok_or_else(gone)?;
    // Called off while it was on its way: not done, here either.
    live.check()?;
    Ok(live)
}

/// [`may_act`], from a call's task.
fn acting(connection: u64, cx: &mut AsyncApp) -> Result<Live, Error> {
    cx.update(|cx| may_act(connection, cx))
}

/// [`acting`], right before something is done to `tab`: which must also
/// still be in the agent's window, and still on the web, whatever it was
/// when the call began.
fn acting_on(connection: u64, tab: u64, cx: &mut AsyncApp) -> Result<Live, Error> {
    let live = acting(connection, cx)?;
    let window = cx
        .update(|cx| window_of(connection, cx))
        .ok_or_else(no_window)?;
    let address = window
        .update(cx, |this, _, cx| {
            this.agent_tab(Some(tab))
                .and_then(|tab| this.agent_tab_address(tab, cx))
        })
        .map_err(|_| no_window())?
        .ok_or_else(|| missing_tab(window, Some(tab), cx))?;
    refuse_own_page(&address)?;
    may_act_in(connection, window, tab, cx)?;
    Ok(live)
}

/// Whether the space `tab` is in still lets the agent act there: the one
/// the tab is in, which need not be where its new tabs go.
fn may_act_in(
    connection: u64,
    window: WindowHandle<BrowserWindow>,
    tab: u64,
    cx: &mut AsyncApp,
) -> Result<(), Error> {
    let space = window
        .update(cx, |this, _, _| this.agent_tab_space(tab))
        .map_err(|_| no_window())?
        .map_err(|_| missing_tab(window, Some(tab), cx))?;
    cx.update(|cx| super::check_tab_space(connection, tab, space, cx))
}

/// Refuses an agent whose window the person has taken over, with the button
/// or Esc there, until they hand it back; one whose window they closed, for
/// good; and one that is no longer on the list at all. Not knowing an agent
/// is no reason to let it act.
fn refuse_if_stopped(connection: u64, cx: &mut App) -> Result<(), Error> {
    let Some(agent) = cx.global::<Agents>().agents.get(&connection) else {
        return Err(gone());
    };
    let closed = || {
        Error::new(
            code::STOPPED,
            "The person closed your window, which stops you. Tell them you have stopped. \
             You can do nothing more in Orbit in this session.",
        )
    };
    if agent.stopped {
        return Err(closed());
    }
    let Some(window) = agent.window else {
        return Ok(());
    };
    match window.update(cx, |this, _, _| this.agent_is_paused()) {
        Ok(false) => Ok(()),
        Ok(true) => Err(taken_over()),
        Err(_) => {
            let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) else {
                return Err(gone());
            };
            // Closed after the agent said it was done, with no call on the
            // way: that ends the task, not the agent. It starts again with
            // no window, as at first, and nothing from before: no space it
            // was let into, no notice about one, nothing still to be done.
            // Found out by a call on its way, the close came during a task.
            if agent.released && agent.in_flight == 0 {
                agent.window = None;
                agent.refs.clear();
                agent.in_space = None;
                agent.entries.clear();
                agent.notice = None;
                agent.live.end();
                agent.live = super::Live::new();
                return Ok(());
            }
            agent.stopped = true;
            Err(closed())
        }
    }
}

/// A call waiting for the person to answer a question is not on its way to
/// a page: while it waits, it does not count among the agent's calls, so a
/// question left unanswered does not keep calls called off for good (see
/// [`super::renew_calls`]).
fn waits_on_person(connection: u64, waiting: bool, cx: &mut App) {
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        match waiting {
            true => {
                agent.in_flight = agent.in_flight.saturating_sub(1);
                // A task is still under way while it waits: a `release`
                // sent alongside does not make a close then a finished one.
                agent.released = false;
                super::renew_calls(agent);
            }
            false => agent.in_flight += 1,
        }
    }
}

/// What a call answers while the person has the window.
fn taken_over() -> Error {
    Error::new(
        code::PAUSED,
        "The person has taken over your window and is using it. Tell them what you were \
         doing, and wait until they hand it back. Then take a new snapshot before you go on: \
         they may have changed the page.",
    )
}

/// What the strip says while a tool runs.
fn doing(method: &str) -> &'static str {
    match method {
        "open" | "navigate" => "Opening a page",
        "tabs" => "Looking at its tabs",
        "close_tab" => "Closing a tab",
        "snapshot" | "read" => "Reading the page",
        "click" => "Clicking",
        "type" => "Typing",
        "press" => "Pressing a key",
        "scroll" => "Scrolling",
        "select" => "Choosing an option",
        "hover" => "Pointing",
        "wait" => "Waiting for the page",
        "screenshot" => "Taking a picture of the page",
        "switch_space" => "Asking to change space",
        _ => "Working",
    }
}

/// Says in the strip of an agent's window what the agent is doing.
fn says(connection: u64, doing: impl Into<gpui::SharedString>, cx: &mut App) {
    let window = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .and_then(|agent| agent.window);
    if let Some(window) = window {
        window
            .update(cx, |this, _, cx| this.agent_does(doing, cx))
            .ok();
    }
}

/// Sends the agent's cursor to a point of its page, and waits for it to get
/// there. The person has that long to press Take over, close the window,
/// turn agents off or close the space, before what the cursor is on its way
/// to do is done: if they did, this is where it ends.
async fn points(
    connection: u64,
    tab: u64,
    at: (f64, f64),
    clicks: bool,
    cx: &mut AsyncApp,
) -> Result<Live, Error> {
    if let Some(window) = cx.update(|cx| window_of(connection, cx)) {
        window
            .update(cx, |this, _, cx| {
                this.agent_points(tab, at.0, at.1, clicks, cx)
            })
            .ok();
        cx.background_executor().timer(crate::browser::GLIDE).await;
    }
    acting_on(connection, tab, cx)
}

/// Whether `method` is a tool this file does.
pub fn does(method: &str) -> bool {
    matches!(
        method,
        "open"
            | "tabs"
            | "navigate"
            | "close_tab"
            | "snapshot"
            | "read"
            | "click"
            | "type"
            | "press"
            | "scroll"
            | "select"
            | "hover"
            | "wait"
            | "screenshot"
            | "switch_space"
            | "release"
    )
}

async fn run(
    connection: u64,
    method: &str,
    params: &Value,
    cx: &mut AsyncApp,
) -> Result<Value, Error> {
    match method {
        "open" => open(connection, params, cx).await,
        "tabs" => tabs(connection, cx),
        "navigate" => navigate(connection, params, cx).await,
        "close_tab" => close_tab(connection, params, cx),
        "snapshot" => snapshot(connection, params, cx).await,
        "read" => {
            let (tab, target) = page_of(connection, params, cx).await?;
            let text = off_main(cx, move || attach(&target)?.read().map_err(failed)).await?;
            acting_on(connection, tab, cx)?;
            Ok(json!({ "text": text, "tab": tab_name(tab) }))
        }
        "click" => click(connection, params, cx).await,
        "type" => type_text(connection, params, cx).await,
        "press" => press(connection, params, cx).await,
        "scroll" => scroll(connection, params, cx).await,
        "select" => select(connection, params, cx).await,
        "hover" => {
            let (tab, target, node, name) = element(connection, params, cx).await?;
            let aimed = target.clone();
            let at = off_main(cx, move || attach(&aimed)?.middle(node).map_err(trouble)).await?;
            let live = points(connection, tab, at, false, cx).await?;
            off_main(cx, move || {
                attach_to_act(&target, &live)?.hover_at(at).map_err(trouble)
            })
            .await?;
            Ok(json!({ "text": format!("The pointer is over {name}.") }))
        }
        "wait" => wait(connection, params, cx).await,
        "screenshot" => screenshot(connection, params, cx).await,
        "switch_space" => switch_space(connection, params, cx).await,
        // Nothing is taken over yet, so there is nothing to let go of.
        "release" => Ok(json!({ "text": "Done." })),
        _ => Err(Error::new(code::UNKNOWN_METHOD, "There is no such tool.")),
    }
}

// The window

/// An agent's window, if it has one that is still open.
fn window_of(connection: u64, cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
    let window = cx.global::<Agents>().agents.get(&connection)?.window?;
    // A window that was closed no longer updates.
    window.update(cx, |_, _, _| ()).ok()?;
    Some(window)
}

fn no_window() -> Error {
    Error::new(
        code::FAILED,
        "You have no window open. Call `open` with an address to open one.",
    )
}

/// An agent's window, opened behind the person's if it has none.
fn window_or_new(connection: u64, cx: &mut App) -> Result<WindowHandle<BrowserWindow>, Error> {
    if let Some(window) = window_of(connection, cx) {
        return Ok(window);
    }
    let name = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .and_then(|agent| agent.name.clone())
        .unwrap_or_else(|| "An agent".to_string());
    let front = crate::browser::frontmost_window(cx).and_then(|front| {
        front
            .update(cx, |_, window, _| {
                crate::window_chrome::window_number(window)
            })
            .ok()
            .flatten()
    });
    let window = crate::open_window(WindowStart::agent(name), cx)
        .ok_or_else(|| Error::new(code::FAILED, "Orbit could not open a window for you."))?;
    window
        .update(cx, |_, window, cx| {
            crate::window_chrome::show_behind(window, front, cx)
        })
        .ok();
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        agent.window = Some(window);
        agent.refs.clear();
    }
    Ok(window)
}

// Spaces

/// Moves an agent's window into one of the person's spaces, or back to the
/// Agents space. A space the person has not opened to agents is not there
/// to go into; one that asks first puts the question in the agent's window
/// and waits for what they press.
async fn switch_space(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    use super::{
        access::{Access, Level},
        Entry,
    };
    use crate::browser::Grant;

    let wanted = params
        .get("space")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if wanted.is_empty() {
        return Err(Error::new(
            code::BAD_REQUEST,
            "`space` is the name or id of a space from `spaces`.",
        ));
    }
    let reason: String = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    let window = cx.update(|cx| window_or_new(connection, cx))?;
    if wanted.eq_ignore_ascii_case("agents") {
        window
            .update(cx, |this, window, cx| this.agent_enters(None, window, cx))
            .map_err(|_| no_window())?;
        cx.update(|cx| super::note_space(connection, None, cx));
        return Ok(json!({
            "text": "You are back in the Agents space: tabs you open from here are signed in \
                     nowhere. Your tabs in other spaces stay open in your window.",
            "current": "agents",
        }));
    }
    // Of the spaces as they are now, one the person has opened to agents.
    let no_such = || {
        Error::new(
            code::REFUSED,
            format!("There is no space called {wanted:?} that you may use. `spaces` lists them."),
        )
    };
    let (spaces, _) = crate::prefs::spaces();
    let space = spaces
        .into_iter()
        .find(|space| {
            space.id.to_string() == wanted || space.name.trim().eq_ignore_ascii_case(wanted)
        })
        .ok_or_else(no_such)?;
    let entry = match Access::load().level(space.id) {
        Level::NoAccess => return Err(no_such()),
        Level::Allowed => Entry::Allowed,
        Level::Ask => {
            let asked = window
                .update(cx, |this, window, cx| {
                    this.agent_asks(space.id, space.name.clone(), reason, window, cx)
                })
                .map_err(|_| no_window())?;
            let said = match asked {
                Some(heard) => {
                    cx.update(|cx| waits_on_person(connection, true, cx));
                    let said = heard.await.unwrap_or(Grant::No);
                    cx.update(|cx| waits_on_person(connection, false, cx));
                    said
                }
                None => Grant::No,
            };
            match said {
                Grant::No => {
                    return Err(Error::new(
                        code::REFUSED,
                        format!(
                            "The person did not let you into {}. Go on without it, or tell \
                             them why you wanted it.",
                            space.name
                        ),
                    ))
                }
                Grant::Once => Entry::Once,
                Grant::Always => {
                    if let Err(error) = Access::load().set(space.id, Level::Allowed) {
                        log::warn!("agents: could not save that a space is allowed: {error}");
                    }
                    Entry::Allowed
                }
            }
        }
    };
    // Waiting on the person, the agent may have been stopped, or the space
    // closed to agents in Settings.
    acting(connection, cx)?;
    if !super::may_stay(Access::load().level(space.id), entry) {
        return Err(no_such());
    }
    window
        .update(cx, |this, window, cx| {
            this.agent_enters(Some(&space), window, cx)
        })
        .map_err(|_| no_window())?;
    cx.update(|cx| super::note_space(connection, Some((space.id, entry)), cx));
    Ok(json!({
        "text": format!(
            "You are now in {}: tabs you open from here go there, signed in as the person is \
             there, so take care: do only what they asked. Your earlier tabs stay open in your \
             window, in the spaces they were opened in, and you can still use them by id; \
             `tabs` says which space each is in.",
            space.name
        ),
        "current": space.id.to_string(),
    }))
}

// Tabs

fn tab_name(tab: u64) -> String {
    format!("t{tab}")
}

/// The tab a call names, as a number: `t14`, or `w1-t14` as the plan first
/// had it.
fn named_tab(params: &Value) -> Result<Option<u64>, Error> {
    let Some(name) = params.get("tab").and_then(Value::as_str) else {
        return Ok(None);
    };
    let number = name
        .rsplit('t')
        .next()
        .and_then(|digits| digits.parse().ok());
    number.map(Some).ok_or_else(|| {
        Error::new(
            code::BAD_REQUEST,
            format!("{name:?} is not a tab id. `tabs` lists yours, such as t3."),
        )
    })
}

fn no_tab() -> Error {
    Error::new(
        code::FAILED,
        "There is no such tab in your window. `tabs` lists the ones you have.",
    )
}

/// Why the tab a call named is not there: the person closed it, or there
/// is no such tab.
fn missing_tab(
    window: WindowHandle<BrowserWindow>,
    named: Option<u64>,
    cx: &mut AsyncApp,
) -> Error {
    let closed_by = named.and_then(|tab| {
        window
            .update(cx, |this, _, _| this.agent_tab_closed_by(tab))
            .ok()
            .flatten()
    });
    // A call naming no tab, after the agent's current one closed.
    let lost = match named {
        None => window
            .update(cx, |this, _, _| this.agent_lost_tab())
            .ok()
            .flatten(),
        Some(_) => None,
    };
    if let Some(tab) = lost {
        return Error::new(
            code::FAILED,
            format!(
                "{} closed, the tab you were working in, so this was not done anywhere. \
                 `tabs` lists the ones left: name one with `tab`, or `open` an address.",
                tab_name(tab)
            ),
        );
    }
    match (closed_by, named) {
        (Some(Closer::Person), Some(tab)) => Error::new(
            code::FAILED,
            format!(
                "The person closed {} in your window. `tabs` lists the ones left; open the address again if you still need it.",
                tab_name(tab)
            ),
        ),
        (Some(Closer::Page), Some(tab)) => Error::new(
            code::FAILED,
            format!(
                "{} closed itself: the page in it closed its window, as a sign-in or payment window does when it is done. `tabs` lists the ones left.",
                tab_name(tab)
            ),
        ),
        _ => no_tab(),
    }
}

/// An address an agent may open: the web, and nothing of the browser's own
/// or the person's disk.
fn web_address(params: &Value) -> Result<String, Error> {
    let given = params
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if given.is_empty() {
        return Err(Error::new(
            code::BAD_REQUEST,
            "`url` is the address to open.",
        ));
    }
    let scheme = given
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    let has_scheme = given.contains("://")
        || matches!(
            scheme.as_deref(),
            Some("about" | "data" | "javascript" | "file" | "blob")
        );
    let url = if has_scheme {
        given.to_string()
    } else if given.starts_with("localhost") || given.starts_with("127.0.0.1") {
        // A server on this Mac seldom has a certificate.
        format!("http://{given}")
    } else {
        format!("https://{given}")
    };
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(url)
    } else {
        Err(Error::new(
            code::REFUSED,
            "You can open web addresses only: those starting with http:// or https://.",
        ))
    }
}

async fn open(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let url = web_address(params)?;
    let new_tab = params
        .get("new_tab")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let window = cx.update(|cx| window_or_new(connection, cx))?;
    // In the agent's current tab, what was there before is another document.
    let before = match new_tab {
        true => None,
        false => current_document(connection, window, cx).await,
    };
    acting(connection, cx)?;
    let tab = window
        .update(cx, |this, window, cx| {
            this.agent_open(&url, new_tab, window, cx)
        })
        .map_err(|_| no_window())?;
    forget_refs(connection, tab, cx);
    let loaded = match arrive(connection, tab, before, cx).await {
        Ok(loaded) => loaded,
        Err(error) => {
            // A tab made for a page that could not be had is no use to keep.
            if new_tab {
                window
                    .update(cx, |this, window, cx| this.agent_close(tab, window, cx))
                    .ok();
            }
            return Err(error);
        }
    };
    describe_tab(window, tab, "Opened", loaded, cx)
}

async fn navigate(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let window = cx
        .update(|cx| window_of(connection, cx))
        .ok_or_else(no_window)?;
    let action = params.get("action").and_then(Value::as_str);
    let url = match action {
        None => Some(web_address(params)?),
        Some(_) => None,
    };
    let (tab, target) = page_of(connection, params, cx).await?;
    let before = off_main(cx, move || attach(&target)?.document().map_err(failed))
        .await
        .ok();
    // Its tab's space may have closed to it while the page was asked.
    acting_on(connection, tab, cx)?;
    let went = window
        .update(cx, |this, window, cx| {
            let go = match (action, url.as_deref()) {
                (Some("back"), _) => Go::Back,
                (Some("forward"), _) => Go::Forward,
                (Some("reload"), _) => Go::Reload,
                (None, Some(url)) => Go::To(url),
                _ => return None,
            };
            Some(this.agent_go(tab, go, window, cx))
        })
        .map_err(|_| no_window())?;
    match went {
        None => {
            return Err(Error::new(
                code::BAD_REQUEST,
                "`action` is back, forward or reload.",
            ))
        }
        Some(false) => return Err(no_tab()),
        Some(true) => {}
    }
    forget_refs(connection, tab, cx);
    let loaded = arrive(connection, tab, before, cx).await?;
    describe_tab(window, tab, "Now at", loaded, cx)
}

/// The document in the tab `open` would reuse, if there is one and it has
/// a page to ask. Any other tab is let alone: neither woken nor shown.
async fn current_document(
    connection: u64,
    window: WindowHandle<BrowserWindow>,
    cx: &mut AsyncApp,
) -> Option<String> {
    let tab = window
        .update(cx, |this, _, _| this.agent_tab_to_reuse())
        .ok()??;
    let params = json!({ "tab": tab_name(tab) });
    let (_, target) = page_of(connection, &params, cx).await.ok()?;
    off_main(cx, move || attach(&target)?.document().map_err(failed))
        .await
        .ok()
}

/// Waits for a tab to have gone where it was sent and loaded: a document
/// other than `before`, if there was one, and then that document complete.
/// Says whether it loaded in time.
async fn arrive(
    connection: u64,
    tab: u64,
    before: Option<String>,
    cx: &mut AsyncApp,
) -> Result<bool, Error> {
    let params = json!({ "tab": tab_name(tab) });
    let (_, target) = page_of(connection, &params, cx).await?;
    off_main(cx, move || {
        let page = attach(&target)?;
        let until = std::time::Instant::now() + LOAD;
        // Going back within a page changes no document, so this only waits
        // a little for one.
        let change_by = std::time::Instant::now() + Duration::from_secs(3);
        while let Some(before) = &before {
            let moved = page.document().is_ok_and(|now| &now != before);
            if moved || std::time::Instant::now() >= change_by {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        let loaded = page.wait(Wait::Arrival, "", left).map_err(failed)?;
        // Chromium shows a page of its own where one could not be had. That
        // is no page to act on: say why instead.
        if page
            .address()
            .is_ok_and(|address| address.starts_with("chrome-error://"))
        {
            let shown = page.read().unwrap_or_default();
            let why = shown
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with("ERR_"))
                .unwrap_or("it could not be reached");
            return Err(failed(format!(
                "The page did not load: {why}. Check the address, or try again."
            )));
        }
        Ok(loaded)
    })
    .await
}

fn describe_tab(
    window: WindowHandle<BrowserWindow>,
    tab: u64,
    did: &str,
    loaded: bool,
    cx: &mut AsyncApp,
) -> Result<Value, Error> {
    let tabs = window
        .update(cx, |this, _, cx| this.agent_tabs(cx))
        .map_err(|_| no_window())?;
    let Some(found) = tabs.iter().find(|listed| listed.id == tab) else {
        return Err(missing_tab(window, Some(tab), cx));
    };
    let title = if found.title.is_empty() {
        "(no title)"
    } else {
        &found.title
    };
    let mut text = format!("{did} {}: {title}\n{}", tab_name(tab), found.url);
    if !loaded {
        text.push_str("\nIt is still loading. `wait` for it before taking a snapshot.");
    }
    Ok(json!({ "text": text, "tab": tab_name(tab), "url": found.url, "loaded": loaded }))
}

fn tabs(connection: u64, cx: &mut AsyncApp) -> Result<Value, Error> {
    let Some(window) = cx.update(|cx| window_of(connection, cx)) else {
        return Ok(json!({ "text": "You have no tabs open. `open` an address.", "tabs": [] }));
    };
    let tabs = window
        .update(cx, |this, _, cx| this.agent_tabs(cx))
        .map_err(|_| no_window())?;
    if tabs.is_empty() {
        return Ok(json!({ "text": "You have no tabs open. `open` an address.", "tabs": [] }));
    }
    let lines: Vec<String> = tabs
        .iter()
        .map(|tab| {
            let mut marks = Vec::new();
            if tab.current {
                marks.push("current");
            }
            if tab.showing {
                marks.push("the person is looking at it");
            }
            if tab.loading {
                marks.push("loading");
            }
            let marks = match marks.is_empty() {
                true => String::new(),
                false => format!(" ({})", marks.join(", ")),
            };
            let title = if tab.title.is_empty() {
                "(no title)"
            } else {
                &tab.title
            };
            let space = match &tab.space {
                Some(space) => format!(" [in {space}]"),
                None => String::new(),
            };
            format!(
                "- {}{space}{marks}: {title} — {}",
                tab_name(tab.id),
                tab.url
            )
        })
        .collect();
    let listed: Vec<Value> = tabs
        .iter()
        .map(|tab| {
            json!({
                "id": tab_name(tab.id),
                "space": tab.space.as_deref().unwrap_or("Agents"),
                "title": tab.title,
                "url": tab.url,
                "loading": tab.loading,
                "showing": tab.showing,
                "current": tab.current,
            })
        })
        .collect();
    let mut text = lines.join("\n");
    // No current tab: it closed, or the agent closed it. Calls must name one.
    if !tabs.iter().any(|tab| tab.current) {
        text.push_str(
            "\nYou have no current tab now, so name the one you mean with `tab`, or `open` an address.",
        );
    // The person chose to look at another tab than the agent's.
    } else if tabs.iter().any(|tab| tab.showing && !tab.current) {
        text.push_str(
            "\nThe person is looking at another tab than your current one. Carry on: your calls still act on your current tab, or on the one you name.",
        );
    }
    Ok(json!({ "text": text, "tabs": listed }))
}

fn close_tab(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let window = cx
        .update(|cx| window_of(connection, cx))
        .ok_or_else(no_window)?;
    let named = named_tab(params)?;
    let tab = window
        .update(cx, |this, _, _| this.agent_tab(named))
        .map_err(|_| no_window())?
        .ok_or_else(|| missing_tab(window, named, cx))?;
    // Closing is acting too: not in a space it may no longer act in.
    may_act_in(connection, window, tab, cx)?;
    let closed = window
        .update(cx, |this, window, cx| {
            this.agent_close(tab, window, cx).then_some(tab)
        })
        .map_err(|_| no_window())?;
    let Some(closed) = closed else {
        return Err(missing_tab(window, named, cx));
    };
    forget_refs(connection, closed, cx);
    Ok(json!({ "text": format!("Closed {}.", tab_name(closed)) }))
}

// Pages

/// The tab a call is about and its page's DevTools target, once the page
/// has one: a tab that was just opened, or was asleep, takes a moment.
async fn page_of(
    connection: u64,
    params: &Value,
    cx: &mut AsyncApp,
) -> Result<(u64, String), Error> {
    let window = cx
        .update(|cx| window_of(connection, cx))
        .ok_or_else(no_window)?;
    let named = named_tab(params)?;
    for _ in 0..TARGET_TRIES {
        acting(connection, cx)?;
        let found = window
            .update(cx, |this, _, cx| {
                let tab = this.agent_tab(named)?;
                let address = this.agent_tab_address(tab, cx).unwrap_or_default();
                Some(refuse_own_page(&address).map(|()| tab))
            })
            .map_err(|_| no_window())?;
        let tab = match found {
            None => return Err(missing_tab(window, named, cx)),
            Some(found) => found?,
        };
        // Before its page is woken, loaded or shown: a tab in a space it
        // may not act in is let alone.
        may_act_in(connection, window, tab, cx)?;
        let target = window
            .update(cx, |this, window, cx| {
                let page = this.agent_page(tab, window, cx);
                page.and_then(|page| page.read(cx).target_id())
            })
            .map_err(|_| no_window())?;
        match target {
            Some(target) => return Ok((tab, target)),
            None => cx.background_executor().timer(TARGET_WAIT).await,
        }
    }
    Err(Error::new(
        code::FAILED,
        "The tab's page did not start. Close the tab and open the address again.",
    ))
}

/// Runs the blocking part of a tool off the main thread.
async fn off_main<T: Send + 'static>(
    cx: &mut AsyncApp,
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    cx.background_executor().spawn(async move { work() }).await
}

/// Attaches to a page, for one call.
fn attach(target: &str) -> Result<Page, Error> {
    Page::attach(target).map_err(failed)
}

/// Attaches to a page to do something in it, just before it is done, if the
/// call is still live (see [`acting_on`] for the rest).
fn attach_to_act(target: &str, live: &Live) -> Result<Page, Error> {
    live.check()?;
    let page = attach(target)?;
    live.check()?;
    Ok(page)
}

/// Whether an agent's tools may work on a tab at `address`: a page of the
/// web, or a blank one. Not one of the browser's own pages, such as Orbit's
/// History or Settings, which would show it every space's history and let
/// it change what agents may do; nor an extension's, DevTools, a page's
/// source, a file on the disk, or a page made of an address (`data:`).
fn is_web(address: &str) -> bool {
    let lower = address.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower == "about:blank"
        || lower.starts_with("about:blank#")
        || lower.starts_with("about:blank?")
}

fn refuse_own_page(address: &str) -> Result<(), Error> {
    match is_web(address) {
        true => Ok(()),
        false => Err(Error::new(
            code::REFUSED,
            format!(
                "That tab shows a page that isn't on the web ({}), and your tools only work \
                 on web pages. Use another tab, or `open` a web address.",
                address.chars().take(80).collect::<String>()
            ),
        )),
    }
}

fn failed(message: String) -> Error {
    Error::new(code::FAILED, message)
}

fn stale(name: &str) -> Error {
    Error::new(
        code::STALE_REF,
        format!("{name} is from a page that has changed since. Take a new snapshot."),
    )
}

fn trouble(trouble: Trouble) -> Error {
    match trouble {
        Trouble::Covered(cover) => Error::new(
            code::FAILED,
            format!(
                "Nothing was clicked: {cover} is on top of it. Deal with that first, such as \
                 by closing it, then take a new snapshot."
            ),
        ),
        Trouble::Gone => Error::new(
            code::STALE_REF,
            "That element is no longer on the page. Take a new snapshot.",
        ),
        Trouble::Ended => Live::called_off(),
        Trouble::TakenOver => taken_over(),
        Trouble::Failed(message) => failed(message),
    }
}

fn forget_refs(connection: u64, tab: u64, cx: &mut AsyncApp) {
    cx.update(|cx| {
        if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
            agent.refs.remove(&tab);
        }
    });
}

async fn snapshot(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let (tab, target) = page_of(connection, params, cx).await?;
    let interactive = params
        .get("interactive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (document, snapshot, heading): (String, Snapshot, String) = off_main(cx, move || {
        let page = attach(&target)?;
        // A page still loading has little to show yet. Not for long: some
        // pages never finish.
        page.wait(Wait::Load, "", SNAPSHOT_LOAD).ok();
        let document = page.document().map_err(failed)?;
        let snapshot = page
            .snapshot(interactive, selector.as_deref())
            .map_err(failed)?;
        // Its first two lines: the title and the address.
        let read = page.read().unwrap_or_default();
        let heading: Vec<&str> = read.lines().take(2).collect();
        Ok((document, snapshot, heading.join("\n")))
    })
    .await?;
    // Read while it may have been called off, or its space closed to it:
    // then what was read is not handed over.
    acting_on(connection, tab, cx)?;
    let nodes = snapshot
        .refs
        .iter()
        .map(|found| {
            let name = match found.name.is_empty() {
                true => format!("the {} {}", found.role, found.id),
                false => format!("the {} \"{}\"", found.role, found.name),
            };
            (found.id.clone(), (found.node, name))
        })
        .collect();
    cx.update(|cx| {
        if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
            agent.refs.insert(tab, TabRefs { document, nodes });
        }
    });
    Ok(json!({
        "text": format!("{heading}\n\n{}", snapshot.text),
        "tab": tab_name(tab),
        "refs": snapshot.refs.len(),
    }))
}

/// The element a call's `ref` names: its tab, the page's target, the
/// element and what to call it. A ref from before the page changed is stale.
async fn element(
    connection: u64,
    params: &Value,
    cx: &mut AsyncApp,
) -> Result<(u64, String, i64, String), Error> {
    let name = params
        .get("ref")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::new(
                code::BAD_REQUEST,
                "`ref` is a ref from `snapshot`, such as e12.",
            )
        })?
        .trim_start_matches('@')
        .to_string();
    let (tab, target) = page_of(connection, params, cx).await?;
    let known = cx.update(|cx| {
        let agent = cx.global::<Agents>().agents.get(&connection)?;
        let refs = agent.refs.get(&tab)?;
        let (node, called) = refs.nodes.get(&name)?;
        Some((refs.document.clone(), *node, called.clone()))
    });
    let Some((document, node, called)) = known else {
        return Err(Error::new(
            code::STALE_REF,
            format!("There is no ref {name} from your latest snapshot of this tab. Take a snapshot first."),
        ));
    };
    // The same document as the snapshot was of, or the ref means nothing.
    let check = target.clone();
    let now = off_main(cx, move || attach(&check)?.document().map_err(failed)).await?;
    if now != document {
        forget_refs(connection, tab, cx);
        return Err(stale(&name));
    }
    Ok((tab, target, node, called))
}

/// After something was done to a page: gives it a moment, and if that sent
/// it to another document, waits for that one and says where it is.
fn followed(page: &Page, before: &str) -> Option<String> {
    std::thread::sleep(SETTLE);
    if page.document().is_ok_and(|now| now == before) {
        return None;
    }
    page.wait(Wait::Arrival, "", FOLLOW).ok();
    page.address().ok()
}

/// How many times a click follows an element the page moves before it is
/// pressed, and how far it may have moved, in pixels, and still be pressed.
const GLIDES: usize = 3;
const MOVED: f64 = 4.;

async fn click(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let (tab, target, node, name) = element(connection, params, cx).await?;
    let button = match params.get("button").and_then(Value::as_str) {
        Some("right") => "right",
        Some("middle") => "middle",
        _ => "left",
    };
    let double = params
        .get("double")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Where, first, so the person sees the cursor get there before it
    // clicks.
    let aimed = target.clone();
    let mut at = off_main(cx, move || attach(&aimed)?.aim(node).map_err(trouble)).await?;
    let mut went = None;
    for _ in 0..GLIDES {
        let live = points(connection, tab, at, true, cx).await?;
        let target = target.clone();
        // Looked at once more right before the press, with no waiting, by
        // the agent that may still act: a page still scrolling, as one does
        // on its own after a choice, has moved the element during the glide,
        // and the press would land on whatever is there now. Then the cursor
        // goes to where it is, so it shows where the click lands.
        let pressed = off_main(cx, move || {
            let page = attach_to_act(&target, &live)?;
            let now = page.aim_now(node).map_err(trouble)?;
            if (now.0 - at.0).abs() > MOVED || (now.1 - at.1).abs() > MOVED {
                return Ok(Err(now));
            }
            let before = page.document().map_err(failed)?;
            page.click_at(now, button, double).map_err(trouble)?;
            Ok(Ok(followed(&page, &before)))
        })
        .await?;
        match pressed {
            Ok(followed) => {
                went = Some(followed);
                break;
            }
            Err(now) => at = now,
        }
    }
    let Some(went) = went else {
        return Err(failed(
            "Nothing was clicked: the page kept moving the element. Wait for it to settle, \
             then take a new snapshot."
                .into(),
        ));
    };
    let text = match went {
        Some(to) => format!("Clicked {name}. The page went to {to}. Take a new snapshot."),
        None => format!("Clicked {name}. Take a new snapshot to see what changed."),
    };
    Ok(json!({ "text": text }))
}

async fn type_text(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new(code::BAD_REQUEST, "`text` is what to type."))?
        .to_string();
    let clear = params
        .get("clear")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let submit = params
        .get("submit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let table = params
        .get("table")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (tab, target, node, name) = match params.get("ref") {
        Some(_) => {
            let (tab, target, node, name) = element(connection, params, cx).await?;
            (tab, target, Some(node), name)
        }
        None => {
            let (tab, target) = page_of(connection, params, cx).await?;
            (tab, target, None, "what has the keyboard".to_string())
        }
    };
    let live = match node {
        Some(node) => {
            let aimed = target.clone();
            let at = off_main(cx, move || attach(&aimed)?.middle(node).map_err(trouble)).await?;
            points(connection, tab, at, false, cx).await?
        }
        None => acting_on(connection, tab, cx)?,
    };
    let window = cx
        .update(|cx| window_of(connection, cx))
        .ok_or_else(no_window)?;
    let taken = window
        .update(cx, |this, _, _| this.agent_taken())
        .map_err(|_| no_window())?;
    // Between keys: a table is many, and the person may take over, or turn
    // agents off, part way.
    let go_on = move || {
        if live.check().is_err() {
            return Err(Trouble::Ended);
        }
        match taken.load(std::sync::atomic::Ordering::SeqCst) {
            true => Err(Trouble::TakenOver),
            false => Ok(()),
        }
    };
    let went = off_main(cx, move || {
        go_on().map_err(trouble)?;
        let page = attach(&target)?;
        let before = page.document().map_err(failed)?;
        page.type_text(node, &text, clear, submit, table, go_on)
            .map_err(trouble)?;
        Ok(followed(&page, &before))
    })
    .await?;
    let then = if submit { ", and pressed Enter" } else { "" };
    let went = went.map_or(String::new(), |to| format!(" The page went to {to}."));
    Ok(json!({ "text": format!("Typed into {name}{then}.{went}") }))
}

async fn press(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::new(
                code::BAD_REQUEST,
                "`key` is the key to press, such as Enter.",
            )
        })?
        .to_string();
    let modifiers: Vec<String> = params
        .get("modifiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if is_browser_shortcut(&key, &modifiers) {
        return Err(Error::new(
            code::REFUSED,
            "That is one of the browser's own shortcuts, not a key for the page, so it was \
             not pressed. Command (meta) is never sent. Use the tools instead: `open`, \
             `navigate` and `close_tab`.",
        ));
    }
    let (tab, target) = page_of(connection, params, cx).await?;
    let live = acting_on(connection, tab, cx)?;
    let pressed = key.clone();
    let went = off_main(cx, move || {
        let page = attach_to_act(&target, &live)?;
        let before = page.document().map_err(failed)?;
        page.press(&key, &modifiers).map_err(trouble)?;
        Ok(followed(&page, &before))
    })
    .await?;
    let went = went.map_or(String::new(), |to| format!(" The page went to {to}."));
    Ok(json!({ "text": format!("Pressed {pressed}.{went}") }))
}

/// Whether a key and what is held with it are the browser's to act on, not
/// the page's: anything with Command, which on a Mac is every browser
/// shortcut (new tab, Settings, History, closing the window), and Control
/// with Tab or a number, which change tab and space.
fn is_browser_shortcut(key: &str, modifiers: &[String]) -> bool {
    let held = |name: &str| {
        modifiers
            .iter()
            .any(|modifier| modifier.eq_ignore_ascii_case(name))
    };
    let command = held("meta") || held("command") || held("cmd");
    let control = held("control") || held("ctrl");
    let switches = key.eq_ignore_ascii_case("tab")
        || (key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_digit()));
    command || (control && switches)
}

async fn scroll(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    if params.get("ref").is_some() {
        let (tab, target, node, name) = element(connection, params, cx).await?;
        let live = acting_on(connection, tab, cx)?;
        off_main(cx, move || {
            attach_to_act(&target, &live)?
                .scroll_to(node)
                .map_err(trouble)
        })
        .await?;
        return Ok(json!({ "text": format!("Scrolled to {name}.") }));
    }
    let amount = params.get("amount").and_then(Value::as_f64).unwrap_or(600.);
    let direction = params
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("down");
    let (dx, dy) = match direction {
        "up" => (0., -amount),
        "left" => (-amount, 0.),
        "right" => (amount, 0.),
        _ => (0., amount),
    };
    let (tab, target) = page_of(connection, params, cx).await?;
    let live = acting_on(connection, tab, cx)?;
    off_main(cx, move || {
        attach_to_act(&target, &live)?
            .scroll_by(dx, dy)
            .map_err(trouble)?;
        std::thread::sleep(SETTLE);
        Ok(())
    })
    .await?;
    Ok(json!({ "text": format!("Scrolled {direction} by {amount} pixels.") }))
}

async fn select(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let wanted: Vec<String> = params
        .get("values")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if wanted.is_empty() {
        return Err(Error::new(
            code::BAD_REQUEST,
            "`values` lists the options to choose, by value or label.",
        ));
    }
    let (tab, target, node, name) = element(connection, params, cx).await?;
    let live = acting_on(connection, tab, cx)?;
    let chosen = off_main(cx, move || {
        attach_to_act(&target, &live)?
            .select(node, &wanted)
            .map_err(trouble)
    })
    .await?;
    Ok(json!({ "text": format!("Chose {} in {name}.", chosen.join(", ")) }))
}

async fn wait(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let what = match params.get("for").and_then(Value::as_str) {
        Some("load") => Wait::Load,
        Some("text") => Wait::Text,
        Some("url") => Wait::Url,
        _ => return Err(Error::new(code::BAD_REQUEST, "`for` is load, text or url.")),
    };
    let value = params
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if value.is_empty() && !matches!(what, Wait::Load) {
        return Err(Error::new(
            code::BAD_REQUEST,
            "`value` is the text to wait for.",
        ));
    }
    let timeout = params
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(10_000);
    let timeout = Duration::from_millis(timeout.min(60_000));
    let (_, target) = page_of(connection, params, cx).await?;
    let came = off_main(cx, move || {
        attach(&target)?.wait(what, &value, timeout).map_err(failed)
    })
    .await?;
    let text = match came {
        true => "It happened.",
        false => "It did not happen in time.",
    };
    Ok(json!({ "text": text, "happened": came }))
}

async fn screenshot(connection: u64, params: &Value, cx: &mut AsyncApp) -> Result<Value, Error> {
    let full_page = params
        .get("full_page")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (tab, target, node) = match params.get("ref") {
        Some(_) => {
            let (tab, target, node, _) = element(connection, params, cx).await?;
            (tab, target, Some(node))
        }
        None => {
            let (tab, target) = page_of(connection, params, cx).await?;
            (tab, target, None)
        }
    };
    let data = off_main(cx, move || {
        attach(&target)?
            .screenshot(node, full_page)
            .map_err(trouble)
    })
    .await?;
    acting_on(connection, tab, cx)?;
    Ok(json!({
        "text": format!("A picture of {}.", tab_name(tab)),
        "image": { "data": data, "mime": "image/png" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_web_can_be_opened() {
        let open = |url: &str| web_address(&json!({ "url": url }));
        assert_eq!(
            open("https://example.com/a").unwrap(),
            "https://example.com/a"
        );
        assert_eq!(open("HTTP://Example.com").unwrap(), "HTTP://Example.com");
        assert_eq!(
            open("example.com/path").unwrap(),
            "https://example.com/path"
        );
        assert_eq!(open("localhost:3000").unwrap(), "http://localhost:3000");
        for refused in [
            "file:///etc/passwd",
            "chrome://settings",
            "chrome-extension://abc/page.html",
            "javascript:alert(1)",
            "data:text/html,hi",
            "about:blank",
        ] {
            assert_eq!(open(refused).unwrap_err().code, code::REFUSED, "{refused}");
        }
        assert_eq!(open("  ").unwrap_err().code, code::BAD_REQUEST);
    }

    #[test]
    fn tools_work_only_on_the_web() {
        for usable in [
            "https://example.com/",
            "HTTP://localhost:3000",
            "about:blank",
            "about:blank#top",
        ] {
            assert!(is_web(usable), "{usable}");
            assert!(refuse_own_page(usable).is_ok());
        }
        for own in [
            "orbit://history",
            "chrome-extension://abcdefghijklmnop/settings.html",
            "chrome://settings",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com/",
            "file:///Users/me/secret.txt",
            "data:text/html,hi",
            "about:settings",
            "javascript:alert(1)",
            "",
        ] {
            assert!(!is_web(own), "{own}");
            assert_eq!(refuse_own_page(own).unwrap_err().code, code::REFUSED);
        }
    }

    #[test]
    fn browser_shortcuts_are_not_pressed() {
        let held = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        assert!(is_browser_shortcut(",", &held(&["meta"])));
        assert!(is_browser_shortcut("y", &held(&["Meta"])));
        assert!(is_browser_shortcut("w", &held(&["shift", "meta"])));
        assert!(is_browser_shortcut("2", &held(&["control"])));
        assert!(is_browser_shortcut("Tab", &held(&["control"])));
        assert!(!is_browser_shortcut("Enter", &[]));
        assert!(!is_browser_shortcut("Tab", &held(&["shift"])));
        assert!(!is_browser_shortcut("a", &held(&["control"])));
        assert!(!is_browser_shortcut("ArrowDown", &held(&["alt"])));
    }

    #[test]
    fn a_tab_is_named_by_its_number() {
        assert_eq!(named_tab(&json!({ "tab": "t14" })).unwrap(), Some(14));
        assert_eq!(named_tab(&json!({ "tab": "w2-t7" })).unwrap(), Some(7));
        assert_eq!(named_tab(&json!({})).unwrap(), None);
        assert_eq!(
            named_tab(&json!({ "tab": "seven" })).unwrap_err().code,
            code::BAD_REQUEST
        );
    }
}
