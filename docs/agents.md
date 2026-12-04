# Agents: Orbit as an MCP server

How an agent that runs outside Orbit, such as Claude Code, Codex or Cursor,
gets to use the browser, and how it should be built. It was planned on Linux
on 2026-11-26 from the code at `17dae58`. The first part is built (see
[Where it stands](#where-it-stands)). Nothing in it has run on a Mac yet.

The rule it follows: **Orbit has no AI in it.** No model, no chat, no API key,
nothing that calls an AI service. It offers a way in, and shows plainly when
something has come in. It is an experimental feature: its switch is under
Settings › Experimental, off by default, and with it off none of this exists.

## Where it stands

The groundwork was built on Linux on 2026-11-26. On 2026-11-27 it ran on a
Mac for the first time, and the agent's window and its tools were built and
tried there (see [Tried on a Mac](#tried-on-a-mac)):

- **The DevTools pipe.** It now routes every message
  (`crates/gpui-cef/src/devtools_router.rs`, tested), and has a long-lived
  `gpui_cef::devtools::Session` with events and a timeout per call.
  `capture_page` uses it.
- **`crates/orbit-agent`.** It has:
  - the socket protocol;
  - the socket checks: a private folder, 0600, the peer's uid, one copy at a
    time;
  - the client;
  - the MCP server;
  - the tool list with its server instructions;
  - the `orbit` binary (`orbit mcp`, `orbit call <tool> [json]`,
    `orbit tools`).

  All of it is tested end to end against a stand-in for Orbit.
- **In Orbit** (`app/src/agent/`):
  - the `agents` setting, off by default, which is the Agents switch under
    Settings › Experimental. Like every experimental switch
    (`settings::EXPERIMENTAL`), it is this Mac's alone: a settings file
    imported from elsewhere (`sync.rs`) never turns it on or off;
  - the socket server, started and stopped with the setting;
  - `hello` and `spaces`;
  - the space levels in `agent-access.json`, which Settings can read
    (`agentSpaces`) and set (`("settings", "agent-access")`);
  - **the agent's window** (`app/src/browser/agent.rs`): an ordinary window
    with one space, Agents, in a profile of its own (`agents-profile`). It
    opens behind the window in front without taking the keyboard, is not
    kept in the session, takes no links from other apps, and draws its pages
    off-screen;
  - **the tools that work in it** (`tools.rs`, and `page.rs` for the DevTools
    side): `open`, `tabs`, `navigate`, `close_tab`, `snapshot`, `read`,
    `click`, `type`, `press`, `scroll`, `select`, `hover`, `wait` and
    `screenshot`. `release` answers and does nothing yet.

  - **the person's spaces:** `switch_space` takes the agent into a space
    the person has opened to agents, or back to Agents. The tabs it opens
    from then on go in that space and load in its profile, signed in as the
    person is. The strip says "in" and the name of the space of the tab
    showing, which is what that page is signed in as, and can differ from
    where new tabs go. `open` with `new_tab: false` stays in the current tab
    only if that is in the space new tabs go in; otherwise it opens a new
    one there, so a page is never opened signed in as the space it left.
    None of the space's own
    tabs or pins come along. Its tabs so far stay in the row, in the spaces
    they were opened in, and keep answering by id; the window keeps showing
    what it shows until the agent opens or acts on a tab in the new space,
    and then takes on that space's look. A space at Ask puts a card over the
    agent's page (Always allow, Don't allow, Allow once) and the call waits
    for the answer; Always allow sets the space to Allowed. The card brings
    Orbit to the front with the agent's window on top (the person may be
    away in another app, and the agent waits on them; the card takes no
    keys, so a stray key press answers nothing), Allow once is the button in color, and the
    two that let the agent in ignore clicks for half a second after the card
    comes up, as the permission strip and the extension install prompt do
    (`meeting::allow_is_ready`), so a click meant for something else can't
    open a space for good. A space with no level answers as if there were
    no such space.

  `take_over` is left out of the tool list until it is built: an agent that
  calls it anyway is told there is no such tool. `release` only answers, for
  now: the window shows Finished when the agent disconnects. It does mark the
  task done, though: if the person closes the window after `release`, with
  no call of the agent's on the way, the agent is not stopped. Its next
  `open` opens a new window in the Agents space, as at first, with nothing
  carried over: no space it was let into, no notice. Any other call starts a
  new task, and closing the window while a call is on the way stops the
  agent for the rest of its session, as before, whatever came last: a
  `release` sent while a click is still running does not make a close
  during that click a finished task.

  - **what the person sees of it:** a window in a space with no color of
    its own. A strip on the window's glass has, after the window's own
    buttons, the agent's name and the space it is in when that is one of the
    person's; in the middle, the address it is at as a pill to be read
    (marked when it is not secure); and on the right a dot that is green
    while it is at work with what it is doing, a button that slides the
    console in and out as a sidebar slides, and Take over. Whether the
    console shows is remembered (`agent_console` in `ui-preferences.json`):
    put away once, it stays away in every agent's window until it is
    brought back. Under it the page is a card, and to its right is the
    console: each call as a line in a monospace font (`click e4`), its first
    word in a color for the kind of call (going somewhere, looking, doing,
    waiting), what came back under it, and how long it took, failures in
    red, the latest at the bottom. Over the page is the agent's cursor: an
    arrow of its own, not the system's, in a bright color that each agent's
    window takes in turn from six, which flies to what is about to be clicked or typed in,
    dips as it clicks and leaves a faint ring, and breathes while it rests.

    **Tabs.** Once the agent has two tabs, a row of them slides in under
    the strip (`app/src/browser/agent_tabs.rs`): each with its icon and
    title, in the order the agent opened them, the one showing raised on
    glass, and a dot in the agent's arrow color on the icon of the tab it
    is at. Tabs open out as they come and close up as they go. The row is
    one for the whole window: tabs from every space the agent has been in,
    those in one of the person's spaces with that space's icon at their
    end, faint. Showing one of those, by anyone, takes the window into its
    space, with no question: the agent was let in already. The window
    follows the agent: the tab it opens or acts on is the one that shows.
    The person may look at another, with a click in the row, Cmd-1 to 9,
    Ctrl-Tab or Cmd-{ and Cmd-}; the window then stays there while the
    agent goes on in its own tab out of sight, and a Follow pill at the
    end of the row takes it back. Clicking the agent's own tab, the agent
    coming to the tab being looked at, or Hand back also follow again. A
    tab worked in out of sight is drawn under the one showing, so its page
    keeps the window's size and paints: snapshots, clicks and screenshots
    of it are as they would be if it showed. So is every tab one of its
    calls worked in out of sight, or that the window left to follow it to
    another, until it has no call on the way, since calls run side by side;
    and such a tab is in use, so Orbit does not put it to sleep. The agent's cursor shows only over the tab showing. The
    person can close any tab, with the × on hover or Cmd-W, but not open
    one, nor bring one back (Cmd-Shift-T and Undo do nothing here); a call
    naming a tab they closed is told "The person closed t3", and one naming
    a tab whose page closed itself, as a sign-in window does when it is
    done, is told that instead. When the tab
    showing closes, the window shows the agent's tab and follows it again.
    A tab a page opens itself, as a link to a new window does, joins the
    row, and opens behind while the person holds another.
    Calls that name no tab act on the agent's current tab, the one it
    opened or acted on last, never on the one the person is looking at:
    with its current tab closed, such a call is told so and does nothing,
    until the agent names a tab or opens one. `tabs` marks both
    (`current`, and "the person is looking at it"). Dev hooks: `ORBIT_DEV_AGENT_LOOK=<seconds>:<n>` looks
    at the nth tab, `ORBIT_DEV_AGENT_FOLLOW=<seconds>` then presses Follow,
    `ORBIT_DEV_AGENT_CLOSE=<seconds>:<n>` closes the nth with its ×, and
    `ORBIT_DEV_AGENT_CLOSE_WINDOW=<seconds>` closes the window.

    While the agent has the window, its page takes nothing from the
    person: a click or a key on it only says "Take over to use this window".
    The browser's own shortcuts still work.

    The button in the strip is Take over. It, or Esc in the window, gives
    the window to the person: every call then answers `paused`, also one
    whose cursor was still on its way, and a table being typed stops
    between two keys, and says to wait and to take a new
    snapshot afterwards, until the person presses Hand back, which is what
    the button becomes. There is no Stop: closing the window is that, and
    answers `stopped` from then on. When the agent disconnects its dot goes
    grey, it says Finished, and the button is "Open in my window", which
    opens the page showing as a tab of the person's own.
    `ORBIT_DEV_AGENT_STOP` and `ORBIT_DEV_AGENT_RESUME` press Take over and
    Hand back in a dev build, for trying it with no pointer.

  - **Settings › Agents:** a tab that is there only while Settings ›
    Experimental › Let agents use Orbit is on. It has how to connect an
    agent (the standard `mcpServers` config that most agents read, or the
    one-line command for Claude Code or for Codex, and a button to copy it),
    and each of the person's spaces with its level: No access, Ask first or
    Allowed. The switch for taking over windows waits for that to exist.

  - **The gates**, checked in Orbit, since nothing the agent says can be
    trusted (`agent/tools.rs`, `agent/mod.rs`):
    - **On every call.** Each tool call checks, as it starts, as it finds its
      page, and again after any wait (the cursor's glide, the Ask card, a
      page loading) right before it does anything to a page, that the agent
      is still connected, its window is open and not taken over, the space
      its new tabs go in still lets it in, and so does the space of the tab
      it acts on, at the level each has now. An agent let in by Allow once
      may stay while the space is at Ask, until it goes into another space:
      Allow once is for that visit, so its tabs there then answer that the
      space asks first again, until it asks with `switch_space`, and what
      its calls still had on the way is not done. One that
      came in because the space was Allowed may not stay at Ask. A tab in a
      space it never went into on the person's say, or in one deleted
      since, is let alone only while that space is Allowed.
    - **A level lowered takes effect at once.** Setting a space to No access
      or Ask in Settings closes every agent's tabs in that space, whether or
      not its new tabs went there, sends its new tabs back to the Agents
      space if they did, takes the space off the window's list, and takes
      back an Ask card about a space now closed. What its calls had on the
      way is not done, and its next call is answered with why, and does
      nothing else.
    - **Fail closed.** An agent that is no longer on the list, because it
      disconnected or the person turned agents off, is stopped, not let
      through. Each call holds a token of its agent's that ends when the
      agent goes, when agents are turned off, or when its window is sent out
      of a space, and the token is looked at once more on the background
      thread just before the DevTools call that clicks, types, presses,
      scrolls, chooses or hovers. Turning agents off also marks every
      agent's window Finished.
    - **Only the web.** The tools work only on a tab at an `http(s)` address
      or `about:blank`, checked on the tab as the call finds it and again
      right before acting. A tab at one of Orbit's own pages, an
      extension's, DevTools, `view-source:`, `file:` or `data:` is refused.
      Orbit's own pages (History, Downloads, About and the rest) asked for
      in an agent's window open in the person's own window instead, as they
      do from a private one; reader mode is not offered there.
    - **No browser shortcuts.** `press` refuses any key with Command (meta)
      held, and Control with Tab or a number, which are the browser's
      shortcuts, not input for the page.
    - **Imports.** Importing from another browser, Safari's export or a
      settings file never goes into an agent's window (or a private one):
      their sidebars hold only their own spaces, and saving one would
      replace the person's. The onboarding page's import goes to the window
      showing that page; a settings file's spaces go to the person's own
      window in front, and with none open nothing is imported and Settings
      says why.

  Not built yet: the mark in the person's own windows on a
  space an agent is in, taking over a window, extensions in the agent's window, and reader mode in `read` (it
  gives the page's text). Esc has not been tried: it needs a real key press.
- **The bundle.** `xtask` builds `orbit` into `Contents/MacOS/orbit`, signs it
  with the rest, and keeps its dSYM.

### Tried on a Mac

What the plan's spike asked, as it turned out on 2026-11-27 (macOS 26.6,
CEF 156):

- **An off-screen page in a second window next to windowed ones** works.
- **`Accessibility.getFullAXTree` and `Input.dispatchMouseEvent` through the
  pipe** work on it: a snapshot, then a click on a ref, followed a link.
- **A screenshot while the window is covered** works.
- **`DOM.getFlattenedDocument` needs `DOM.enable`** in the session first.
  Without it the secret fields could not be listed, and a card number showed
  in a snapshot. A snapshot now fails if they cannot be listed.
- **A page that cannot be had is a page of Chromium's own**
  (`chrome-error://`), loaded and complete. `open` and `navigate` now answer
  with its `ERR_` code instead of saying they opened it.
- **Showing a window from inside a gpui update** logs "RefCell already
  borrowed": AppKit tells gpui at once. `show_behind` does it a turn later.
- **A new tab is `about:blank` and complete** before it starts for its
  address, so `open` waits for a document somewhere else (`Wait::Arrival`).
- **The socket's path** has to fit in 103 bytes (see How it fits together).
- Not tried: Esc before an off-screen page sees the key, and a sign-in popup.
- Seen once and not explained: an agent's window that was in front of the
  person's some time after it opened behind it. Three others stayed behind.

A screenshot shows what the page shows, a card number in a field included:
only snapshots leave secret fields out.

To try it in a dev build:

1. Turn on Settings › Experimental › Let agents use Orbit (or put `"agents": true`
   in `~/Library/Application Support/Orbit Browser/settings.json`).
2. Start Orbit.
3. Run `target/bundle/orbit-browser.app/Contents/MacOS/orbit call spaces`.
   It should list the Agents space.
4. Run `orbit call open '{"url": "https://example.com"}'`. A green window
   opens behind yours with the page in it. Each `orbit call` is an agent of
   its own, with a window of its own: for more than one step, use `orbit mcp`.

Next, on the Mac: the spike in [Order of work](#order-of-work), then the agent
window and the page tools, the Agents tab, the cursor, and taking over.

## What the person sees

- **Settings › Experimental** lists the experimental features, each with a
  switch, all off, under "These work, but may change or break. Tell us what
  you find." Agents is the first: "Let agents use Orbit".
- **Settings › Agents** is a tab of its own, shown once that switch is on. It
  has:
  - the line to paste into an agent's setup,
    `claude mcp add orbit -- "/Applications/Orbit Browser.app/Contents/MacOS/orbit" mcp`,
    with a copy button;
  - **which spaces agents can use.** Each space has one of three levels:
    No access, Ask or Allowed. New spaces start at No access.
  - "Let agents take over my windows", a second switch (see
    [Taking over a window](#taking-over-a-window)).
- **The Agents space.** There is always a space called Agents. It has its own
  sign-ins and starts empty. An agent starts there, and can only go into
  your other spaces at the level you chose:
  - **No access:** the agent isn't told the space exists.
  - **Ask:** the first time the agent wants to go in, its window asks you:
    Allow once, Always allow, or Don't allow. Always allow sets the space to
    Allowed, which Settings then shows.
  - **Allowed:** it goes in without asking, signed in as you are there.

  So whose sign-ins an agent uses depends on which space it is in.
- **The agent window.** When an agent first opens a page, Orbit opens a
  window of the agent's own, behind the one in front. It has:
  - the agent's tabs only;
  - a coloured edge;
  - a strip at the top with the agent's name, what it is doing, and Stop;
  - a cursor of its own that glides to what it clicks, rings it, and ripples
    as it clicks. Your own pointer is never moved.
- **Take over**, or Esc, in that window gives it to you (as built, this
  replaced the Stop and Resume first planned here):
  - the agent's calls answer "paused" at once, so it can tell its user,
    rather than waiting;
  - Hand back gives the window back. Its next call should take a new
    snapshot, since you may have changed the page;
  - until you take over, a click or key in the agent's page only says "Take
    over to use this window".
- **Closing the window** stops the agent: its calls answer "stopped" from
  then on.
- **It's always clear that an agent is at work:**
  - in its own window: the edge, the strip and the cursor;
  - in your windows: a small mark in the sidebar on each space an agent is
    working in ("Claude Code is working here"). Clicking the mark brings its
    window forward.
- **One agent per window.** Each agent gets its own agent window. A window
  that one agent is using, its own or one it has taken over, refuses every
  other agent ("another agent is using this window").
- **Taking over one of your windows** only happens after a prompt in that
  window: Allow once, Always allow, or Don't allow.
- When the agent disconnects, the strip says it has finished and the window
  stays, so the result can be looked at. "Move to my window" moves a tab
  into one of your spaces. The window is never saved in the session, so it
  doesn't come back after a restart.

## How it fits together

```
Claude Code ──stdio, MCP──▶ orbit mcp ──Unix socket──▶ Orbit
                            (Contents/MacOS/orbit)     ├─ agent window (gpui)
                                                       └─ DevTools pipe ──▶ pages
```

- `orbit` is a small binary in the app bundle. `orbit mcp` speaks MCP on stdin
  and stdout, and turns each tool call into one request on Orbit's socket. It
  holds no state of its own. One MCP connection is one agent: one socket
  connection, one agent window.
- Orbit listens on `<profile>/agent.sock` only while the switch is on. A
  socket's path can be 103 bytes at most on macOS, and the profile folder
  takes 43 of them after the home folder, so under a home with a long name
  the socket is in the account's cache folder instead, as
  `orbit-agent-<a number for the profile>.sock`
  (`protocol::socket_for_profile`, which both ends use).
- Orbit reads and drives pages through the DevTools pipe it already runs in
  its own process (`crates/gpui-cef/src/platform/cef/devtools_pipe.rs`).
  Nothing opens a DevTools port.

## The MCP tools

Claude Code shows these as `mcp__orbit__snapshot` and so on. The names and
the snapshot format follow agent-browser's, so an agent that knows that loop
already knows this one: take a snapshot, act on a ref, take a new snapshot
after the page changes.

| Tool | Arguments | Answer |
|---|---|---|
| `open` | `url`, `new_tab` (default true) | the tab's id. The first call opens the agent window |
| `tabs` | | the tabs this agent may use: id, title, address, loading, which one shows |
| `navigate` | `tab`, `url` or `action` (back, forward, reload) | the address it got to |
| `close_tab` | `tab` | |
| `snapshot` | `tab`, `interactive` (default true), `selector` | the page as a list, `- button "Sign in" [ref=e34]` |
| `read` | `tab` | the page's visible text (reader mode's article is planned) |
| `click` | `ref`, `double`, `button` | what was clicked, or what covered it |
| `type` | `ref`, `text`, `clear`, `submit`, `table` | Text goes in as it is, tabs and line breaks too. With `table`, tab presses Tab and line break presses Enter, for a spreadsheet, and each cell's first character goes in as a key press (a Sheets cell drops text inserted without one). Never by guessing from the text: in a message box Tab reaches Send and Enter sends |
| `press` | `key`, `modifiers` | |
| `scroll` | `ref`, or `direction` and `amount` | |
| `select` | `ref`, `values` | |
| `hover` | `ref` | |
| `wait` | `for` (load, text, url), `value`, `timeout_ms` | whether it happened |
| `screenshot` | `tab`, `ref`, `full_page` | a PNG, as MCP image content |
| `spaces` | | the spaces this agent may see, each with its level (Ask or Allowed), which one its new tabs go in, and the space of its current tab when that differs |
| `switch_space` | `space`, `reason` | its new tabs go in that space from then on; its tabs so far stay where they are, and the window keeps showing what it shows. For an Ask space it waits for your answer |
| `take_over` | `space` or `front`, `reason` | planned, not listed yet: waits for your answer; then that window's tabs |
| `release` | `summary` | answers "Done." for now; planned: lets go of taken-over windows and marks the agent window finished |

`tab` may be left out to mean the agent's current tab, the one it opened or
acted on last, which need not be the one showing. Tab ids are strings such
as `t14`: an agent has one window, so a tab's number in it is enough
(`next_tab_id`, `app/src/browser.rs`). `w2-t14`, as the plan first had it,
is still taken.

Running JavaScript in a page (`eval`) is left out on purpose. It may come later
as a separate grant.

**Server instructions.** MCP lets a server send a short guide when a client
connects, and Claude Code passes it to the model. Orbit's guide explains the
snapshot loop, that refs go stale after a navigation, that the agent works in a
window of its own, and what Take over and closing the window do to its
calls. This replaces a
separate skill file.

## In Orbit

A new module, `app/src/agent/`:

### `socket.rs`: the way in

- It starts when the switch is turned on, or at launch when it is on, and
  stops when it is turned off. Stopping closes every connection.
- **The folder.** The socket is created only if the profile folder is a real
  folder owned by the user and nobody else can write to it.
- **The socket.** It is bound with the process's umask, most likely making it
  0755, and made 0600 right after (`crates/orbit-agent/src/socket.rs`).
  Nobody else could connect in between: connecting needs write permission
  on the socket, which 0755 gives only its owner.
- **One owner.** A `flock` on the socket's name with `.lock` after it makes
  sure only one copy of Orbit serves the socket.
- **The peer.** `getpeereid` must give the user's own uid.
- **Threads.** A listener thread, and one thread per connection, read
  newline-delimited JSON: `{id, method, params}` → `{id, result}` or
  `{id, error: {code, message}}`. Requests reach the main thread through a
  `futures::channel::mpsc::unbounded`, pumped by `cx.spawn` as in
  `app/src/browser/notifications.rs:56-69`. Each request carries a oneshot
  channel for its reply.
- **Not a dev hook.** The socket works in signed releases. It is a feature the
  person turns on, unlike `ORBIT_DEBUG_PORT`, which `app/src/dev.rs` keeps out
  of signed releases.

### `session.rs`: one agent

An `AgentSession` holds:

- the client's name, from MCP's `initialize` (`clientInfo.name`). That is the
  client's own word, so it's shown but never trusted;
- its agent window, once there is one;
- the windows it has taken over;
- its refs per tab;
- whether it is paused or stopped.

It ends when the connection closes.

### `window.rs`: the agent window

The agent window is an ordinary `BrowserWindow` with a new field,
`agent: Option<AgentId>`. It is set from a new field on `WindowStart`
(`app/src/browser/links.rs:38`) and opened with `crate::open_window`
(`app/src/main.rs:69`).

- **Not saved.** `save_session`, `leave_session` and `note_shown_space` return
  early for it, as they do for a private window
  (`app/src/browser/session.rs:202-239`). Only the session calls are gated, so
  it still gets extensions, which `browser.rs:920` would skip.
- **Not the target of outside links.** `frontmost_window`
  (`app/src/browser/links.rs:175`) skips it, so a link from another app never
  lands there.
- **Its spaces.** It starts in the Agents space. It holds only the spaces the
  agent may use: the Agents space plus those set to Ask or Allowed. A private
  window already narrows its spaces the same way (`become_private`,
  `links.rs:449`).
  - In one of your spaces, the agent window shows that space's pinned tabs and
    uses its profile, with tabs of its own beside them.
  - Your windows' Today tabs are never shown to it.
- **Levels are checked in Orbit,** on every call: the space the agent's new
  tabs go in and the space of the tab it acts on, against the level now (see
  "The gates" above). Lowering a space to No access or Ask closes the agent's
  tabs there, and sends its new tabs back to the Agents space if they went
  there.
- **Pages render off-screen.** `build_webview` (`browser.rs:1547`) sets
  `windowed: false` for agent windows. gpui then draws the page, so the
  cursor, ring and strip can sit on top of it (`crates/gpui-cef/src/lib.rs:7`).
  The page also keeps drawing when the window is covered, and its size stays
  fixed, so snapshots and screenshots don't vary. Extension pages already run
  off-screen next to windowed pages (`browser/extensions.rs:775-791`).
- **Opens behind.** The window opens without taking focus, as
  `ORBIT_DEV_BACKGROUND` does today.

### `cursor.rs`: the cursor

The cursor is a gpui element drawn as an `.absolute()` child after the page in
`render_page` (`browser.rs:4325`), as the loading sweep already is. It has no
mouse handlers, so it never takes a click.

- It glides from where it was to the target box in about 250 ms, rings the
  box with its ref, then ripples.
- The real click is sent when it arrives.
- The agent's name rides beside it.
- `fast: true` on the session skips the animation.

### `page.rs`: reading and acting

Everything here goes through the DevTools pipe on a background thread. The
pipe blocks its caller and must stay off the main thread
(`devtools_pipe.rs:172`).

- **Snapshot.** `Accessibility.getFullAXTree`, cut down to what matters, with
  refs `e1`… mapped to `backendDOMNodeId`.
  - It is adapted from agent-browser's `cli/src/native/snapshot.rs` and
    `element.rs` (Apache-2.0, credited in a NOTICE).
  - Password fields, and fields whose `autocomplete` names a card or a one-time
    code, are listed without their value.
  - Refs are forgotten when the page navigates. An old ref answers "ref e12 is
    stale, take a new snapshot" instead of clicking whatever is there now.
- **Click.**
  1. `DOM.scrollIntoViewIfNeeded`, then `DOM.getContentQuads` for the point.
  2. `DOM.getNodeForLocation` there, to see whether something covers the
     target. If it does, the answer names the cover instead of clicking.
  3. `Input.dispatchMouseEvent`. The event is trusted, and the browser routes
     it into iframes.

  This needs no new input API in `Webview`, whose `send_mouse_*` methods are
  private (`crates/gpui-cef/src/platform/cef/mod.rs:1512-1596`).
- **Type.** `DOM.focus`, then `Input.insertText`. `press` uses
  `Input.dispatchKeyEvent`.
- **Read.** `reader.js` (`app/src/page_scripts/reader.js`), run through
  `Runtime.evaluate` with `returnByValue` and checked by `reader::article`
  (`app/src/reader.rs:154`). When the page has no article (under 200
  characters), the page's `innerText` is used instead, cut to a limit.
- **Screenshot.** `Page.captureScreenshot`, as `capture_page` already does.

### `takeover.rs`: taking over a window

`take_over` puts a notice card on the target window, built like
`render_usage_question` (`app/src/browser/session.rs:580-615`). Notice cards
already cut holes in windowed pages (`app/src/browser/notice.rs`).

- **The card.** It says "Claude Code wants to use this window", the agent's
  stated reason, and which space it will see. Its buttons are Allow once,
  Always allow and Don't allow. Escape and the initial focus go to Don't
  allow.
- **While it's allowed**, the window gets the coloured edge and the strip.
  Esc stops the agent.
- **The cursor in your windows.** Your pages are native views, so gpui can't
  draw a cursor over them. In a taken-over window the agent works without one
  at first. Drawing it there needs a transparent native layer above
  Chromium's view, a later addition to `crates/gpui-cef`.
- **What can be taken over.** Only if "Let agents take over my windows" is on,
  and only a window showing a space that isn't No access. It always asks,
  even for an Allowed space, because it's your view and not the agent's.
  Always allow there remembers the space for taking over; Settings lists it
  with Remove.
- **One agent per window.** A window that another agent controls answers
  `take_over` with "another agent is using this window".
- **Names can't be proven.** Every grant is a convenience, not protection,
  because the client's name can't be checked. What protects you is the
  levels, which Orbit checks itself, the visible strip and Esc.

### Settings › Agents

- **The two switches**, `agents` and `agents_take_over`, are `bool`s in
  `app/src/settings.rs`, done as `float_videos` is: the field, `Default`,
  `from_json`, `to_json` and `with_change`. `agents` is built; it is listed
  in `settings::EXPERIMENTAL`, kept from this Mac by
  `Settings::keep_experimental` when a settings file is imported, and is a
  row in the Experimental tab of `app/src/extensions/settings.html`. The
  Agents tab's button is hidden while it is off (`showAgents` in
  `settings.js`).
- **The levels** are kept by space id in `agent-access.json` in the profile
  (`app/src/agent/access.rs`), as `none`, `ask` or `allowed`, apart from the
  spaces themselves in `SharedSpaces`, so nothing about a space changes for
  someone who never turns agents on. Spaces without one are `none`.
- **The tab.** The Agents tab is a new section of the settings page. Its list
  of spaces, each with a three-way choice, needs a little JavaScript, and a
  `("settings", "agent-access")` request in `pages.rs` beside
  `change_setting`.
- **The Agents space** is made the first time the switch is turned on. Its
  profile is a fresh one (`profiles::folder`, `app/src/browser/profiles.rs:57`).
  It isn't shown in your windows' space list.

## In `crates/gpui-cef`: the DevTools pipe

The pipe was built for one-off commands. The agent needs more:

- **Events.** The reader thread drops every message without an `id`
  (`devtools_pipe.rs:121-123`). It should route events by `sessionId` to
  whoever subscribed. Navigation forgets refs, `wait` needs load events, and
  `Target.detachedFromTarget` has to fail calls waiting on that session
  instead of letting them time out.
- **Long-lived sessions.** A public `Session` with `attach(target)`,
  `call(method, params, timeout)`, `subscribe()` and `detach()`. Today
  `capture_page` attaches and detaches for every command
  (`devtools_pipe.rs:236-258`).
- **Per-call timeouts.** `ANSWER_TIMEOUT` is a fixed 10 s.
- **Re-exports.** Add the new API to `lib.rs:63` and to the stubs in
  `platform/mod.rs` for the other platforms.

A tab finds its target through `Webview::target_id()` (`mod.rs:1037`).

## The `orbit` binary

- **The crate.** `crates/orbit-agent` builds the `orbit` binary. It uses only
  `serde_json` and `libc`, with no tokio: MCP over stdio is newline-delimited
  JSON-RPC (`initialize`, `tools/list`, `tools/call`, `ping`,
  `notifications/cancelled`).
- **Errors.** If the socket isn't there, every tool answers "Orbit isn't
  running, or Settings › Agents is off". It doesn't start Orbit on its own.
- **The bundle** (`xtask/src/bundle.rs`):
  - build it next to the two binaries at line 123;
  - copy it to `Contents/MacOS/orbit` after `lay_out`, before signing;
  - `xtask/src/sign.rs` already signs every Mach-O it walks past as a plain
    executable with the hardened runtime;
  - update the dSYM list in `xtask/src/dsym.rs:108-124` and the file count in
    the `sign.rs` test (line 334).
- **An `orbit` command in the terminal.** Settings could offer to link
  `/usr/local/bin/orbit`, as VS Code does with `code`. That's optional; the
  setup line uses the full path.

## Order of work

0. **A spike on a Mac.** Each of these could change the plan, so test them
   before building on them:
   - an off-screen page in a second window next to windowed ones;
   - `Accessibility.getFullAXTree` and `Input.dispatchMouseEvent` through the
     pipe on that page;
   - a screenshot while the window is covered;
   - an Esc binding firing before an off-screen page sees the key;
   - **a sign-in popup.** Off-screen, a popup opens as a tab without
     `window.opener` (`crates/gpui-cef/src/platform/cef/handlers.rs:807`), so
     "Sign in with Google" popups may fail in the agent window.
1. **The pipe:** events, sessions, timeouts. Unit tests for the routing.
2. **The socket, the switch, and `orbit mcp`** with `tabs`, `open`,
   `navigate`, `close_tab`, `read` and `screenshot`. The agent window here is a
   plain window, flagged and kept out of the session.
3. **Snapshot, refs and acting:** `snapshot`, `click`, `type`, `press`,
   `scroll`, `select`, `hover`, `wait`.
4. **The agent window's look:** the strip, the edge, Stop and Esc, the cursor,
   "Move to my window", and the finished state.
5. **Spaces and taking over:** the Agents tab with its levels, the Agents
   space, `spaces`, `switch_space` and its Ask prompt, the sidebar mark in
   your windows, the take-over card, `take_over`, `release`.
6. **Around it:**
   - smoke-test checks that run `Contents/MacOS/orbit mcp` against the test
     app (`scripts/smoke_test.py`, as reader mode is checked at line 1486);
   - the website's privacy page: Orbit sends nothing anywhere, but what an
     agent reads goes wherever that agent sends it;
   - the README;
   - the NOTICE for agent-browser.

## Decisions

Settled on 2026-11-26:

- Agents can move between spaces, at the level each space is given in
  Settings › Agents. Whose sign-ins an agent uses follows from that.
- A window has at most one agent. Each agent has its own window, and each
  agent's cursor has its own colour.
- It must always be clear when an agent is at work, in its own window and in
  yours.

Proposed, not yet agreed:

- The sidebar mark in your windows on spaces an agent is working in.
- Taking over always asks, even in an Allowed space.
