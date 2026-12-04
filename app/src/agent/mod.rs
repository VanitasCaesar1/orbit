//! Agents outside Orbit, such as Claude Code, using the browser.
//!
//! Orbit has no AI in it. With Settings › Agents › Let agents use Orbit on,
//! it listens on a socket in its profile folder, and an agent reaches it
//! through `orbit mcp` (the `orbit-agent` crate). Each connection is one
//! agent. See `docs/agents.md` for the whole design.
//!
//! - [`server`]: the socket's threads.
//! - [`access`]: which of the person's spaces agents may use.
//! - [`snapshot`]: a page as an agent reads it.
//!
//! - [`tools`]: what each tool does, in the agent's own window
//!   (`browser/agent.rs`).
//! - [`page`]: reading a page and acting in it, over DevTools.
//!
//! What is built so far: the socket, the agent's window, the tools that work
//! in it, and going into those of the person's spaces they have opened to
//! agents. Taking over the person's own windows is not built: `take_over` is
//! left out of the tool list.

pub mod access;
pub mod page;
pub mod server;
pub mod snapshot;
pub mod tools;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use futures::{channel::mpsc, StreamExt};
use gpui::{App, Global, WindowHandle};
use orbit_agent::protocol::{self, code, Error, Reply, Request, PROTOCOL};
use serde_json::{json, Value};

use self::{
    access::{Access, Level},
    server::{Inbound, Replies, Serving},
};

/// One agent, for as long as its connection lasts.
struct Agent {
    replies: Replies,
    /// Who it says it is, once it has said hello. Its own word, so shown,
    /// never trusted.
    name: Option<String>,
    /// Its window, once it has opened something. It stays when the agent
    /// leaves, so what it did can be looked at.
    window: Option<WindowHandle<crate::browser::BrowserWindow>>,
    /// The refs of its latest snapshot of each tab.
    refs: HashMap<u64, tools::TabRefs>,
    /// The person closed its window, which stops it for good.
    stopped: bool,
    /// The last call it started was `release`: it said it was done. A
    /// window closed while that holds and no call is on the way only ends
    /// that task, and its next `open` opens a new one, in the Agents space.
    /// Closed while a call is on the way, it stops the agent, as ever.
    released: bool,
    /// How many of its calls are on the way.
    in_flight: usize,
    /// Each of the person's spaces it went into on the person's say, and
    /// how: what lets it act in its tabs there. Allow once lasts until it
    /// goes into another space.
    entries: HashMap<u64, Entry>,
    /// Which of the person's spaces its window is in, and on what terms:
    /// `None` in the Agents space.
    in_space: Option<(u64, Entry)>,
    /// What its next call is told instead of being done: why its window was
    /// sent back to the Agents space.
    notice: Option<Error>,
    /// Ends when the agent goes, or is sent out of a space, so that what its
    /// calls still had on the way is not done.
    live: Live,
}

impl Drop for Agent {
    // Gone from the list, as when it disconnects or agents are turned off:
    // nothing it asked for is done after this.
    fn drop(&mut self) {
        self.live.end();
    }
}

/// How an agent's window came into one of the person's spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The space was Allowed, or the person pressed Always allow.
    Allowed,
    /// The space asks first, and the person pressed Allow once.
    Once,
}

/// Whether an agent that came into a space on `entry` may stay there at the
/// level the space has now. It is asked on every call: a level lowered
/// takes effect at once.
fn may_stay(level: Level, entry: Entry) -> bool {
    match level {
        Level::Allowed => true,
        // Only on the person's answer to this very agent's question.
        Level::Ask => entry == Entry::Once,
        Level::NoAccess => false,
    }
}

/// Whether what an agent's call set going may still be done. A call holds
/// the one its agent had when it started, and looks at it right before it
/// does anything to a page, after any wait: it ends when the agent goes,
/// when agents are turned off, and when its window is sent out of a space.
#[derive(Clone)]
pub(crate) struct Live(Arc<AtomicBool>);

impl Live {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    fn end(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn ended(&self) -> bool {
        !self.0.load(Ordering::SeqCst)
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        match self.0.load(Ordering::SeqCst) {
            true => Ok(()),
            false => Err(Self::called_off()),
        }
    }

    /// What a call that was called off answers.
    pub(crate) fn called_off() -> Error {
        Error::new(
            code::REFUSED,
            "That was not done, or not all of it: while it was on its way, the person turned \
             agents off or changed which spaces you may use, or you left a space you were let \
             into once. Call `spaces` to see where you are now.",
        )
    }
}

struct Agents {
    serving: Option<Serving>,
    agents: HashMap<u64, Agent>,
    inbound: mpsc::UnboundedSender<Inbound>,
}

impl Global for Agents {}

/// Starts listening if agents are on. Once, at launch.
pub fn init(cx: &mut App) {
    let (inbound, mut received) = mpsc::unbounded();
    cx.set_global(Agents {
        serving: None,
        agents: HashMap::new(),
        inbound,
    });
    cx.spawn(async move |cx| {
        while let Some(message) = received.next().await {
            cx.update(|cx| receive(message, cx));
        }
    })
    .detach();
    apply_setting(cx);
}

/// Listens, or stops listening, as the setting now says. Turning agents off
/// hangs up on every agent at once.
pub fn apply_setting(cx: &mut App) {
    let wanted = crate::settings::current().agents;
    let Some(agents) = cx.try_global::<Agents>() else {
        return;
    };
    match (wanted, agents.serving.is_some()) {
        (true, false) => {
            let Some(path) = socket_path() else {
                log::warn!("agents: there is no profile folder to put the socket in");
                return;
            };
            let inbound = agents.inbound.clone();
            match server::serve(&path, inbound) {
                Ok(serving) => {
                    log::info!("agents: listening at {}", path.display());
                    cx.global_mut::<Agents>().serving = Some(serving);
                }
                Err(error) => log::warn!("agents: could not listen at {}: {error}", path.display()),
            }
        }
        (false, true) => {
            let agents = cx.global_mut::<Agents>();
            if let Some(serving) = agents.serving.take() {
                serving.stop();
            }
            // Dropping them ends what any of their calls had on the way.
            let gone: Vec<Agent> = agents.agents.drain().map(|(_, agent)| agent).collect();
            for window in gone.iter().filter_map(|agent| agent.window) {
                window.update(cx, |this, _, cx| this.agent_left(cx)).ok();
            }
            drop(gone);
            log::info!("agents: stopped listening");
        }
        _ => {}
    }
}

/// Where the socket goes: where `orbit` looks for this profile's, unless a
/// development build is told otherwise.
fn socket_path() -> Option<PathBuf> {
    if let Ok(path) = crate::dev::var(protocol::SOCKET_OVERRIDE) {
        return Some(PathBuf::from(path));
    }
    Some(protocol::socket_for_profile(&crate::prefs::profile_dir()?))
}

fn receive(message: Inbound, cx: &mut App) {
    match message {
        Inbound::Opened {
            connection,
            replies,
        } => {
            cx.global_mut::<Agents>().agents.insert(
                connection,
                Agent {
                    replies,
                    name: None,
                    window: None,
                    refs: HashMap::new(),
                    stopped: false,
                    released: false,
                    in_flight: 0,
                    entries: HashMap::new(),
                    in_space: None,
                    notice: None,
                    live: Live::new(),
                },
            );
        }
        Inbound::Closed { connection } => {
            if let Some(agent) = cx.global_mut::<Agents>().agents.remove(&connection) {
                let name = agent.name.as_deref().unwrap_or("An agent");
                log::info!("agents: {name} left");
                // Its window stays, and says it has finished.
                if let Some(window) = agent.window {
                    window.update(cx, |this, _, cx| this.agent_left(cx)).ok();
                }
            }
        }
        Inbound::Request {
            connection,
            request,
        } => {
            let id = request.id;
            if let Some(outcome) = handle(connection, request, cx) {
                reply(connection, id, outcome, cx);
            }
        }
    }
}

/// Answers request `id` of an agent, if it is still there to hear it.
fn reply(connection: u64, id: u64, outcome: Result<Value, Error>, cx: &mut App) {
    if let Some(agent) = cx.global::<Agents>().agents.get(&connection) {
        agent.replies.send(Reply { id, outcome }.to_line()).ok();
    }
}

/// Answers a request, or starts on it: `None` is a tool that answers when
/// its page has done what was asked.
fn handle(connection: u64, request: Request, cx: &mut App) -> Option<Result<Value, Error>> {
    let known = cx.global::<Agents>().agents.contains_key(&connection);
    let said_hello = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .is_some_and(|agent| agent.name.is_some());
    if known && said_hello && tools::does(&request.method) {
        tools::start(connection, request, cx);
        return None;
    }
    Some(answer(connection, &request, cx))
}

fn answer(connection: u64, request: &Request, cx: &mut App) -> Result<Value, Error> {
    let said_hello = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .is_some_and(|agent| agent.name.is_some());
    match request.method.as_str() {
        "hello" => hello(connection, &request.params, cx),
        _ if !said_hello => Err(Error::new(code::REFUSED, "Say hello first.")),
        "spaces" => Ok(spaces(connection, cx)),
        method if orbit_agent::tools::find(method).is_some() => Err(Error::new(
            code::NOT_YET,
            format!(
                "This version of {} can't do `{method}` yet. Tell the person it is still \
                 being built.",
                crate::brand::SHORT_NAME
            ),
        )),
        method => Err(Error::new(
            code::UNKNOWN_METHOD,
            format!("There is no method called {method:?}."),
        )),
    }
}

fn hello(connection: u64, params: &Value, cx: &mut App) -> Result<Value, Error> {
    let protocol = params.get("protocol").and_then(Value::as_u64);
    if protocol != Some(PROTOCOL) {
        return Err(Error::new(
            code::REFUSED,
            format!(
                "This `orbit` speaks protocol {}, and {} speaks {PROTOCOL}. Use the `orbit` \
                 inside the app.",
                protocol.map_or("unknown".to_string(), |protocol| protocol.to_string()),
                crate::brand::SHORT_NAME,
            ),
        ));
    }
    let name = params["client"]["name"]
        .as_str()
        .map(clean_name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "An agent".to_string());
    log::info!("agents: {name} connected");
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        agent.name = Some(name);
    }
    Ok(json!({
        "protocol": PROTOCOL,
        "orbit": env!("CARGO_PKG_VERSION"),
        "name": crate::brand::NAME,
    }))
}

/// A name an agent gave itself, made fit to show the person: one line, no
/// control or direction characters, not too long. It could otherwise pass
/// itself off as something else in Orbit's own prompts.
fn clean_name(name: &str) -> String {
    let printable: String = name
        .chars()
        .map(|character| if character.is_whitespace() { ' ' } else { character })
        .filter(|character| {
            !character.is_control()
                && !matches!(character, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let joined = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(40).collect()
}

/// The spaces agents may use. The Agents space is always there; the
/// person's own spaces only at the level they chose for each.
fn spaces(connection: u64, cx: &mut App) -> Value {
    // Which of them its window is in now, if it has a window.
    let window = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .and_then(|agent| agent.window);
    let current = window
        .and_then(|window| window.update(cx, |this, _, _| this.agent_space()).ok())
        .flatten();
    // The space of its current tab, which can be another.
    let working = window
        .and_then(|window| {
            window
                .update(cx, |this, _, _| {
                    let tab = this.agent_tab(None)?;
                    Some((tab, this.agent_tab_space(tab).ok()?))
                })
                .ok()
        })
        .flatten();
    let access = Access::load();
    let mut listed = vec![json!({ "id": "agents", "name": "Agents", "level": "allowed" })];
    let mut lines = vec!["- Agents (yours; signed in nowhere)".to_string()];
    for (id, name) in crate::browser::space_names(cx) {
        let level = access.level(id);
        if level == Level::NoAccess {
            continue;
        }
        listed.push(json!({ "id": id.to_string(), "name": name, "level": level.as_str() }));
        let how = match level {
            Level::Ask => "asks the person first",
            _ => "allowed",
        };
        lines.push(format!("- {name} (id {id}; {how})"));
    }
    let (here, at) = match &current {
        Some((id, name)) => (id.to_string(), name.as_str()),
        None => ("agents".to_string(), "Agents"),
    };
    lines.push(format!("Tabs you open go in {at}."));
    if let Some((tab, space)) = working {
        let name = space.map_or("Agents".to_string(), |(_, name)| name);
        if name != at {
            lines.push(format!("Your current tab, t{tab}, is in {name}."));
        }
    }
    json!({
        "text": lines.join("\n"),
        "spaces": listed,
        "current": here,
    })
}

/// Where `orbit` is, the program an agent runs to reach this Orbit, for
/// Settings › Agents to write each agent's setup with. It sits beside the
/// browser in the app. `None` where there is no such file, as when run
/// outside a bundle.
pub fn tool_path() -> Option<String> {
    let orbit = std::env::current_exe().ok()?.with_file_name("orbit");
    orbit.is_file().then(|| orbit.display().to_string())
}

/// Each of the person's spaces with the level agents have in it, for
/// Settings › Agents. Spaces that are gone lose their level here.
pub fn space_levels(cx: &App) -> Value {
    let names = crate::browser::space_names(cx);
    let mut access = Access::load();
    access.keep_only(&names.iter().map(|(id, _)| *id).collect::<Vec<_>>());
    let spaces: Vec<Value> = names
        .into_iter()
        .map(|(id, name)| {
            json!({ "id": id.to_string(), "name": name, "level": access.level(id).as_str() })
        })
        .collect();
    Value::from(spaces)
}

/// Notes which of the person's spaces an agent's window is now in, and on
/// what terms: `None` for the Agents space.
pub(crate) fn note_space(connection: u64, space: Option<(u64, Entry)>, cx: &mut App) {
    if let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) {
        agent.in_space = space;
        // Allow once was for that visit: going anywhere else ends it, for
        // the tabs it opened there too.
        // What its calls still had on the way in such a space is not done,
        // unless it is going right back in on the same terms.
        let going_to = space.map(|(id, _)| id);
        let ends = agent
            .entries
            .iter()
            .any(|(id, entry)| *entry == Entry::Once && Some(*id) != going_to);
        agent.entries.retain(|_, entry| *entry == Entry::Allowed);
        if ends {
            cancel_calls(agent);
        }
        if let Some((id, entry)) = space {
            agent.entries.insert(id, entry);
        }
    }
}

/// Ends what an agent's calls on the way still had to do. The token stays
/// ended until none is on the way, so a call that was waiting cannot pick
/// up a new one and go on; the next call after them gets a new one
/// ([`renew_calls`]).
fn cancel_calls(agent: &mut Agent) {
    agent.live.end();
    renew_calls(agent);
}

/// A new token for an agent whose token ended, once none of its calls is on
/// the way.
fn renew_calls(agent: &mut Agent) {
    if agent.in_flight == 0 && agent.live.ended() {
        agent.live = Live::new();
    }
}

/// Whether an agent may act in a tab of `space` (`None`, the Agents space,
/// it always may): the space still lets it in, at the level it has now,
/// on the terms it went in on. Asked of the tab a call acts on, whichever
/// space the agent's new tabs go in.
pub(crate) fn check_tab_space(
    connection: u64,
    tab: u64,
    space: Option<(u64, String)>,
    cx: &mut App,
) -> Result<(), Error> {
    let Some((space, name)) = space else {
        return Ok(());
    };
    let agent = cx
        .global::<Agents>()
        .agents
        .get(&connection)
        .ok_or_else(tools::gone)?;
    // A tab that got there some other way came in on no answer of theirs.
    let entry = agent.entries.get(&space).copied().unwrap_or(Entry::Allowed);
    let level = Access::load().level(space);
    if may_stay(level, entry) {
        return Ok(());
    }
    let why = match level {
        Level::Ask => format!(
            "{name} asks the person first, and you are no longer let in there: you went into \
             another space since they allowed you once. Call `switch_space` with {name:?} to \
             ask again"
        ),
        _ => format!("{name} is closed to agents now"),
    };
    Err(Error::new(
        code::REFUSED,
        format!("Nothing was done in t{tab}: {why}. `tabs` lists your tabs and their spaces."),
    ))
}

/// The check every call makes, as it starts and again before it does
/// anything to a page: whether the space the agent's window is in still
/// lets it in, at the level it has now. If not, the window goes back to the
/// Agents space, its tabs in that space close, and the agent is told why.
pub(crate) fn check_space(connection: u64, cx: &mut App) -> Result<(), Error> {
    let agent = cx
        .global_mut::<Agents>()
        .agents
        .get_mut(&connection)
        .ok_or_else(tools::gone)?;
    if let Some(notice) = agent.notice.take() {
        return Err(notice);
    }
    let (window, noted) = (agent.window, agent.in_space);
    let Some(window) = window else {
        return Ok(());
    };
    let here = window
        .update(cx, |this, _, _| this.agent_space())
        .ok()
        .flatten();
    let Some((space, name)) = here else {
        return Ok(());
    };
    // A window that got there some other way, such as by a shortcut the
    // person pressed in it, came in on no answer of theirs.
    let entry = noted
        .filter(|(noted, _)| *noted == space)
        .map_or(Entry::Allowed, |(_, entry)| entry);
    let level = Access::load().level(space);
    if may_stay(level, entry) {
        return Ok(());
    }
    send_back(connection, space, &name, level, cx);
    let agent = cx.global_mut::<Agents>().agents.get_mut(&connection);
    Err(agent
        .and_then(|agent| agent.notice.take())
        .unwrap_or_else(tools::gone))
}

/// Sends an agent's window out of one of the person's spaces, back to the
/// Agents space, and closes its tabs there. What its calls had on the way
/// is not done, and its next call is told why.
fn send_back(connection: u64, space: u64, name: &str, level: Level, cx: &mut App) {
    let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) else {
        return;
    };
    let window = agent.window;
    let was_in = agent.in_space.is_some_and(|(noted, _)| noted == space);
    let entered = agent.entries.contains_key(&space);
    let left = window
        .and_then(|window| {
            window
                .update(cx, |this, window, cx| {
                    this.agent_leaves_space(space, window, cx)
                })
                .ok()
        })
        .unwrap_or_default();
    if !(left.home || left.closed_tabs || was_in || entered) {
        return;
    }
    let Some(agent) = cx.global_mut::<Agents>().agents.get_mut(&connection) else {
        return;
    };
    let home = left.home || was_in;
    if home {
        agent.in_space = None;
    }
    agent.entries.remove(&space);
    // Whatever its calls had on the way, in that space or another, is not
    // done: its tabs there are gone, and it is told why first.
    agent.refs.clear();
    cancel_calls(agent);
    let what = match level {
        Level::Ask => format!("set {name} to ask first again"),
        _ => format!("closed {name} to agents"),
    };
    let closed = match left.closed_tabs {
        true => format!("the tabs you had in {name} are closed"),
        false => format!("you may no longer act in {name}"),
    };
    let then = match home {
        true => format!(
            "so {closed}, and the tabs you open from here go in the Agents space, signed in \
             nowhere"
        ),
        false => format!("so {closed}"),
    };
    agent.notice = Some(Error::new(
        code::REFUSED,
        format!(
            "Nothing was done: the person {what}, {then}. Tell them what you were doing \
             there. `spaces` lists where you may go now."
        ),
    ));
    log::info!("agents: sent an agent's window out of a space it may no longer be in");
}

/// After a space's level is lowered: every agent's window in it goes back
/// to the Agents space, with its tabs there closed, and a question about
/// going into a space now closed is taken back.
fn lowered(space: u64, name: &str, level: Level, cx: &mut App) {
    let Some(agents) = cx.try_global::<Agents>() else {
        return;
    };
    let windows: Vec<(u64, WindowHandle<crate::browser::BrowserWindow>)> = agents
        .agents
        .iter()
        .filter_map(|(connection, agent)| Some((*connection, agent.window?)))
        .collect();
    for (connection, window) in windows {
        if level == Level::NoAccess {
            window
                .update(cx, |this, _, cx| this.agent_withdraws_question(space, cx))
                .ok();
        }
        send_back(connection, space, name, level, cx);
    }
}

/// Sets one space's level, as Settings › Agents asks: `{"space": id,
/// "level": "none" | "ask" | "allowed"}`. A level lowered takes effect at
/// once, for agents already there too.
pub fn set_space_level(request: &Value, cx: &mut App) -> Result<(), String> {
    let space = match &request["space"] {
        Value::String(id) => id.parse::<u64>().ok(),
        other => other.as_u64(),
    }
    .and_then(|id| {
        crate::browser::space_names(cx)
            .into_iter()
            .find(|(space, _)| *space == id)
    })
    .ok_or("There is no such space")?;
    let (space, name) = space;
    let level = request["level"]
        .as_str()
        .and_then(Level::parse)
        .ok_or("A space's level is none, ask or allowed")?;
    let saved = Access::load()
        .set(space, level)
        .map_err(|error| format!("Could not save which spaces agents may use: {error}"));
    // Even if it could not be saved: what the person asked for is less.
    if level != Level::Allowed {
        lowered(space, &name, level, cx);
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cant_dress_up_as_something_else() {
        assert_eq!(clean_name("Claude Code"), "Claude Code");
        assert_eq!(clean_name("Evil\u{202E}edoC"), "EviledoC");
        assert_eq!(
            clean_name("two\nlines\tand  spaces"),
            "two lines and spaces"
        );
        assert_eq!(clean_name(&"x".repeat(100)).len(), 40);
    }

    #[test]
    fn a_lowered_level_counts_at_once() {
        for entry in [Entry::Allowed, Entry::Once] {
            assert!(may_stay(Level::Allowed, entry));
            assert!(!may_stay(Level::NoAccess, entry));
        }
        // At Ask, only an agent the person let in themselves.
        assert!(may_stay(Level::Ask, Entry::Once));
        assert!(!may_stay(Level::Ask, Entry::Allowed));
    }

    #[test]
    fn a_call_on_its_way_is_not_done_once_its_agent_has_gone() {
        let live = Live::new();
        let held = live.clone();
        assert!(held.check().is_ok());
        live.end();
        assert_eq!(held.check().unwrap_err().code, code::REFUSED);
    }

    #[test]
    fn the_profile_folder_is_where_orbit_agent_looks() {
        assert_eq!(protocol::PROFILE_FOLDER, crate::brand::NAME);
    }
}
