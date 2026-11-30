//! The browser: Chromium with a gpui shell. Its name is in `brand.rs`.
//!
//! The window is a sheet of glass. macOS blurs the desktop behind it, and the
//! sidebar sits directly on that blur. The page is a rounded card floating
//! next to it. CEF renders the page off-screen, so gpui can clip it, shadow
//! it, and draw on top of it like any other element.

mod actions;
mod agent;
mod app_icon;
mod archive;
mod assets;
mod brand;
mod browser;
mod browser_import;
mod calc;
mod command_bar;
mod crash;
mod crash_report;
mod default_browser;
mod dev;
mod downloads;
mod extensions;
mod feedback;
mod history;
mod keychain;
mod link_drop;
mod logging;
mod login_item;
mod move_to_applications;
mod notifications;
mod page_channel;
mod prefs;
mod reader;
mod restore;
mod routes;
mod screen_capture;
mod session;
mod settings;
mod site_settings;
mod spelling;
mod style;
mod sync;
mod system;
mod telemetry;
mod text_input;
mod updates;
mod url;
mod window_chrome;

use std::panic::{catch_unwind, AssertUnwindSafe};

use gpui::{
    point, prelude::*, px, size, App, Bounds, Global, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowHandle, WindowOptions,
};
use gpui_cef::{Runtime, RuntimeOptions};

use crate::{
    actions::*,
    assets::Assets,
    browser::{Arrivals, BrowserWindow, WindowStart},
    session::SavedWindow,
};

/// The browser engine, for what needs it from anywhere in the app.
pub struct Engine(pub Runtime);

impl Global for Engine {}

/// Opens a window at the place `start` says, or else in the middle of the
/// screen. A window that cannot open is logged here: there is nothing more
/// a caller could tell the user.
fn open_window(start: WindowStart, cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
    let options = window_options(&start, cx);
    let opened = cx.open_window(options, |window, cx| {
        window.on_window_should_close(cx, ask_before_closing_the_last);
        cx.new(|cx| BrowserWindow::new(start, window, cx))
    });
    match opened {
        Ok(handle) => Some(handle),
        Err(error) => {
            log::error!("could not open a window: {error}");
            None
        }
    }
}

/// Closing the last window quits, which cuts off what is downloading: so it
/// asks first, as Quit does, while the window is still there to ask in. Says
/// whether the window can close now.
///
/// Every window that can be the last one open asks: the browser's, Settings
/// and a little window. With none of them left there is nobody to ask.
fn ask_before_closing_the_last(window: &mut gpui::Window, cx: &mut App) -> bool {
    let running = downloads::Downloads::global(cx).read(cx).list().running();
    if running == 0 || cx.windows().len() > 1 {
        return true;
    }
    let answer = ask_about_downloads(window, running, cx);
    cx.spawn(async move |cx| {
        if answer.await == Ok(1) {
            cx.update(|cx| {
                browser::finish_session(cx);
                cx.quit();
            });
        }
    })
    .detach();
    false
}

/// Closes `window` the way its close button does: the last one asks first
/// while something is downloading.
fn close_window(window: &mut gpui::Window, cx: &mut App) {
    if ask_before_closing_the_last(window, cx) {
        window.remove_window();
    }
}

/// "Quit while downloads are in progress?", with Cancel first, so Return
/// keeps them going. gpui only gives Escape to a cancel button, and a cancel
/// button loses Return, so Escape does nothing here. Quit is answer 1.
fn ask_about_downloads(
    window: &mut gpui::Window,
    running: usize,
    cx: &mut App,
) -> futures::channel::oneshot::Receiver<usize> {
    window.prompt(
        gpui::PromptLevel::Warning,
        "Quit while downloads are in progress?",
        Some(&downloads::quit_warning(running)),
        &[
            gpui::PromptButton::new("Cancel"),
            gpui::PromptButton::new("Quit"),
        ],
        cx,
    )
}

/// Where a window goes and what frames it, for what it is to open with.
fn window_options(start: &WindowStart, cx: &App) -> WindowOptions {
    let place = start
        .saved()
        .and_then(|saved| browser::restored_place(saved, cx));
    let display_id = place.map(|(_, display)| display).or(start.display());
    // An agent's window opens where the person last left one, fitted to
    // the screen (`browser::agent_place`).
    let (bounds, display_id) = if start.is_agent() && start.bounds().is_none() {
        let (bounds, display) = browser::agent_place(cx);
        (Some(bounds), display)
    } else {
        (place.map(|(bounds, _)| bounds), display_id)
    };
    let bounds = bounds.map_or_else(
        || {
            WindowBounds::Windowed(
                start
                    .bounds()
                    .unwrap_or_else(|| Bounds::centered(None, size(px(1280.), px(860.)), cx)),
            )
        },
        |bounds| bounds,
    );
    // A first run is a smaller window, in the middle of the screen. It is
    // held at that size once it is open (`begin_onboarding`): a window made
    // unresizable from the start never shows its page.
    let first_run = !start.is_private() && !start.is_agent() && browser::onboarding_is_next();
    let (bounds, display_id) = if first_run {
        let (width, height) = browser::ONBOARDING_WINDOW;
        let middle = Bounds::centered(None, size(px(width), px(height)), cx);
        (WindowBounds::Windowed(middle), None)
    } else {
        (bounds, display_id)
    };
    let title = if start.is_private() {
        concat!("Private – ", brand::name!())
    } else if start.is_agent() {
        concat!("Agent – ", brand::name!())
    } else {
        brand::NAME
    };
    WindowOptions {
        window_bounds: Some(bounds),
        display_id,
        // An agent's window does not come to the front or take the keyboard:
        // whoever opens it puts it behind the window in front
        // (`window_chrome::show_behind`).
        focus: !start.is_agent(),
        show: !start.is_agent(),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            // The sidebar draws its own titlebar strip; keep only the
            // traffic lights, centered in it.
            appears_transparent: true,
            traffic_light_position: Some(point(
                px(style::TRAFFIC_LIGHTS_ORIGIN.0),
                px(style::TRAFFIC_LIGHTS_ORIGIN.1),
            )),
        }),
        window_background: WindowBackgroundAppearance::Blurred,
        // Below this the sidebar and the page no longer both fit.
        window_min_size: Some(size(px(720.), px(480.))),
        ..Default::default()
    }
}

/// The look of the space `start`'s window will open on: the one it showed
/// last, or the one the browser was last left in.
fn first_theme(start: &WindowStart) -> style::SpaceTheme {
    // The looks alone: the spaces' pin icons are not needed for a color.
    let (spaces, current) = prefs::space_looks();
    let showed = start.saved().and_then(|saved| saved.current_space);
    let space = spaces
        .iter()
        .find(|(id, _)| Some(*id) == showed)
        .or_else(|| spaces.get(current))
        .or_else(|| spaces.first());
    space.map_or_else(|| style::theme_preset(0), |(_, theme)| theme.clone())
}

/// A window where `start`'s window will be, with nothing in it yet, covered
/// in its space's color. The color is a cover over the window and not
/// something drawn in it: the window is on the screen before anything has
/// been drawn, and bare, it is light glass, which under a dark browser shows
/// as a flash. See [`launch`].
fn open_ahead(start: &WindowStart, cx: &mut App) -> Option<WindowHandle<BrowserWindow>> {
    let options = window_options(start, cx);
    let theme = first_theme(start);
    let opened = cx.open_window(options, |window, cx| {
        // Light or dark first: a space's color is not the same in both.
        style::set_appearance(window.appearance());
        window_chrome::set_ground(window, Some(theme.tint().0));
        cx.new(BrowserWindow::waiting)
    });
    match opened {
        Ok(handle) => Some(handle),
        Err(error) => {
            log::error!("could not open a window ahead of the engine: {error}");
            None
        }
    }
}

/// Fills in a window opened ahead of the engine, and says whether it did.
fn open_waiting(
    ahead: WindowHandle<BrowserWindow>,
    start: WindowStart,
    cx: &mut App,
) -> Option<WindowHandle<BrowserWindow>> {
    let opened = ahead.update(cx, |this, window, cx| {
        window.on_window_should_close(cx, ask_before_closing_the_last);
        this.open(start, window, cx);
        // The cover goes once the browser has drawn itself under it: taken
        // away now, the window would be bare for the frame in between.
        window.on_next_frame(|window, _| window_chrome::set_ground(window, None));
    });
    match opened {
        Ok(()) => Some(ahead),
        Err(error) => {
            log::error!("could not fill in a window opened ahead of the engine: {error}");
            None
        }
    }
}

/// macOS sends addresses as soon as it can, which can be before anything
/// else in here has run.
fn listening_for_urls(application: gpui::Application, arrivals: Arrivals) -> gpui::Application {
    application.on_open_urls(move |urls| arrivals.arrive(urls));
    application
}

/// The windows a start opens: what the last run left, or one new one when it
/// left none. `None` is that new one, which opens with whatever addresses
/// launched the app, and those are not looked at until the engine is up.
struct FirstWindows {
    starts: Vec<Option<WindowStart>>,
    /// The windows opened ahead of the engine, one for each of `starts` and
    /// in their order, where that was done.
    ahead: Vec<Option<WindowHandle<BrowserWindow>>>,
    /// The tabs that were out in little windows.
    little: Vec<session::SavedLittle>,
    /// The tabs come back without loading: the last run did not quit, and a
    /// page may be why. See `restore.rs`.
    asleep: bool,
    notice: Option<restore::Notice>,
}

/// A folder of the old name's that could not be moved this launch, for the
/// first window to say so.
static NOT_MOVED: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Plans them. Not before this copy is known to be the one that stays: it
/// counts the launch against the last run (`restore::plan`) and takes the
/// note of a panic to report (`crash::last_run_notice`), both only once.
fn plan_first_windows() -> FirstWindows {
    // Marked as running before any of it is restored: see `load_to_run`.
    let session = session::load_to_run();
    let plan = restore::plan(session.clean_exit);
    let crash = crash::last_run_notice(plan.last_run_quit());
    let mut windows: Vec<_> = session
        .windows
        .into_iter()
        .filter(SavedWindow::worth_restoring)
        .collect();
    let mut little = session.little;
    if plan.asleep {
        // A window made for them shows the space the browser was last in.
        let (spaces, current) = prefs::space_looks();
        let shown = spaces.get(current).or_else(|| spaces.first());
        let shown = shown.map(|(id, _)| *id);
        restore::little_into_window(&mut windows, std::mem::take(&mut little), shown);
    }
    let restored = windows.iter().any(SavedWindow::has_tabs);
    let mut starts: Vec<_> = windows
        .into_iter()
        .map(|saved| Some(WindowStart::restored(saved)))
        .collect();
    if starts.is_empty() {
        starts.push(None);
    }
    FirstWindows {
        starts,
        ahead: Vec::new(),
        little,
        asleep: plan.asleep,
        notice: restore::Notice::new(crash, &plan, restored, NOT_MOVED.get().cloned()),
    }
}

/// Brings back what the last run left, or opens a new window, each in the
/// window opened ahead for it where one was. A window that cannot come back
/// must not cost the others, and with none open at all there is nothing to
/// run.
fn open_first_windows(first: FirstWindows, arrivals: &Arrivals, cx: &mut App) {
    // Links that launched the app open with what comes back, or instead of
    // the home page.
    let mut urls = arrivals.take_waiting(cx);
    browser::restore_asleep(first.asleep, cx);
    let mut ahead = first.ahead.into_iter();
    let mut windows = Vec::new();
    for start in first.starts {
        let start = start.unwrap_or_else(|| WindowStart::arrived(std::mem::take(&mut urls)));
        let opened = match ahead.next().flatten() {
            Some(ahead) => open_waiting(ahead, start, cx),
            None => open_window(start, cx),
        };
        windows.extend(opened);
    }
    if windows.is_empty() {
        match open_window(WindowStart::arrived(std::mem::take(&mut urls)), cx) {
            Some(window) => windows.push(window),
            None => crash::fail_to_start("no window would open"),
        }
    }
    browser::restore_asleep(false, cx);
    browser::restore_little(first.little, cx);
    // For Start Without Restoring, which closes these and none opened later.
    // Before the links that launched the app open: one of those can get a
    // little window of its own, and that one did not come back.
    browser::note_came_back(cx);
    if !urls.is_empty() {
        browser::open_urls(urls, cx);
    }
    // The tabs those links became, here or as what a first window opened
    // with, are not from the last run: a fresh start keeps them.
    browser::launch_links_opened(cx);
    if let (Some(notice), Some(window)) = (first.notice, windows.first()) {
        window
            .update(cx, |this, _, cx| this.show_crash_notice(notice, cx))
            .ok();
    }
    // A first launch asks on the welcome page instead.
    if settings::current().onboarded && telemetry::should_ask() {
        if let Some(window) = windows.first() {
            window
                .update(cx, |this, _, cx| this.ask_about_usage_counts(cx))
                .ok();
        }
    }
}

/// Whether a copy of the browser already has the profile open, as far as can
/// be told without Chromium: its lock in the profile names the process that
/// holds it. A lock left by a copy that is gone names nobody alive.
fn another_copy_is_running() -> bool {
    brand::profile_dir().is_some_and(|dir| brand::profile_in_use(&dir))
}

/// Where a start has got to, and how long after `main` began, in the log
/// under `RUST_LOG=perf=debug`: for seeing where a launch's time goes.
fn startup_mark(step: &str) {
    static BEGAN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let began = BEGAN.get_or_init(std::time::Instant::now);
    log::debug!(target: "perf", "startup: {step} at {:.1} ms", began.elapsed().as_secs_f64() * 1000.);
}

/// The first thing a start does: opens the windows, empty, and leaves the
/// rest for [`finish_launch`] at their first frame.
///
/// macOS takes some tens of milliseconds to put a new window on the screen,
/// and the engine takes about as long again to start. With the engine first,
/// those came one after the other, and the window was made, drawn and then
/// waited for. Opened first and sent to macOS at once, the window is on its
/// way to the screen while the engine starts, and is there in its space's
/// color a moment before the browser is in it: nothing is done later than it
/// was, and the window is up sooner.
fn launch(cef: &Runtime, arrivals: &Arrivals, cx: &mut App) {
    startup_mark("the app is running");
    // Not ahead of the engine when a copy is already running: this one is
    // about to hand over and go, and a window that opens to close again is
    // worse than none. Nor behind other windows, where a window is not drawn
    // and its first frame may never come.
    // Dev tool: ORBIT_DEV_BACKGROUND=1 opens behind whatever is in
    // front, for test runs while someone is using the Mac.
    let in_front = crate::dev::var("ORBIT_DEV_BACKGROUND").is_err();
    if !in_front || another_copy_is_running() {
        finish_launch(cef, None, arrivals, in_front, cx);
        return;
    }
    // Only now that this copy looks to be the one that stays: planning
    // counts the launch and takes the last run's notes, which a copy that
    // only hands over and goes must leave for the one that is running.
    let mut first = plan_first_windows();
    first.ahead = first
        .starts
        .iter()
        .map(|start| match start {
            Some(start) => open_ahead(start, cx),
            None => open_ahead(&WindowStart::home(), cx),
        })
        .collect();
    cx.activate(true);
    window_chrome::tell_the_screen_now();
    startup_mark("windows opened ahead");
    let Some(frame_of) = first.ahead.iter().flatten().next().copied() else {
        finish_launch(cef, Some(first), arrivals, false, cx);
        return;
    };
    // Whichever comes first has the rest of the start, and the other finds
    // it taken: the frame nearly always, and the wait when the window is
    // somewhere it is not drawn, another desktop or behind a locked screen.
    // From the frame it is put off to the end of the turn: a window cannot
    // be asked for from inside its own frame, and the rest asks.
    let rest = std::rc::Rc::new(std::cell::Cell::new(Some((
        cef.clone(),
        first,
        arrivals.clone(),
    ))));
    let on_frame = rest.clone();
    let scheduled = frame_of.update(cx, |_, window, _| {
        window.on_next_frame(move |_, cx| {
            cx.defer(move |cx| {
                if let Some((cef, first, arrivals)) = on_frame.take() {
                    guarded(|| finish_launch(&cef, Some(first), &arrivals, false, cx));
                }
            });
        });
    });
    if let Err(error) = scheduled {
        log::error!("the first window went before its first frame: {error}");
    }
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(250))
            .await;
        cx.update(|cx| {
            if let Some((cef, first, arrivals)) = rest.take() {
                guarded(|| finish_launch(&cef, Some(first), &arrivals, false, cx));
            }
        });
    })
    .detach();
}

/// Runs a part of the start that gpui calls from inside AppKit, where a
/// panic cannot unwind: left alone it aborts with nothing said to anyone.
fn guarded(part: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(part)).is_err() {
        // In case restoring is what tripped: the next launch starts without
        // the session, and says where it was put. It is renamed, not
        // deleted, so it can be put back.
        let aside = session::set_aside();
        restore::note_set_aside(aside.as_deref());
        crash::fail_to_start("a panic during launch");
    }
}

/// Starts the engine, sets the app up, and opens the browser's windows: by
/// filling in those opened ahead, or new. `activate` brings the app to the
/// front, where [`launch`] has not already. Without `first` the windows are
/// planned here, once the engine has started and so no other copy is running.
fn finish_launch(
    cef: &Runtime,
    first: Option<FirstWindows>,
    arrivals: &Arrivals,
    activate: bool,
    cx: &mut App,
) {
    match cef.start(cx) {
        Ok(()) => {}
        // Orbit is running, and has what this launch was given.
        Err(gpui_cef::Error::AlreadyRunning) => {
            log::info!("another copy is running, leaving it to open this");
            std::process::exit(0);
        }
        Err(err) => crash::fail_to_start(&format!("the browser runtime would not start: {err}")),
    }
    startup_mark("the engine has started");
    let first = first.unwrap_or_else(plan_first_windows);
    let mut events = cx.to_async();
    cef.on_event(move |event| browser::on_runtime_event(event, &mut events));
    cx.set_global(Engine(cef.clone()));
    browser::init(cx);
    browser::start_notifications(cx);
    agent::init(cx);
    downloads::Downloads::init(cx);
    history::History::init(cx);

    actions::bind_keys(cx);
    text_input::bind_keys(cx);
    command_bar::bind_keys(cx);
    cx.set_menus(actions::menus(&[]));
    cx.set_dock_menu(actions::dock_menu());
    app_icon::apply(&settings::current().app_icon);
    // Not while a first run has the browser to itself.
    cx.on_action(|_: &NewWindow, cx| {
        if !browser::onboarding_under_way() {
            open_window(WindowStart::home(), cx);
        }
    });
    cx.on_action(|_: &NewPrivateWindow, cx| match WindowStart::private() {
        _ if browser::onboarding_under_way() => {}
        Some(start) => {
            open_window(start, cx);
        }
        None => log::error!("could not make a private window's store"),
    });
    cx.on_action(|_: &MakeDefaultBrowser, cx| system::make_default_browser(cx));
    cx.on_action(|_: &BringAllToFront, cx| cx.activate(true));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(updates::check_for_updates);
    feedback::init(cx);
    // Deferred: the window the shortcut went to is out of reach until the
    // action has been handled, and its tabs have to be saved too.
    // While something is downloading, quitting asks first: quitting would
    // cut the download off.
    cx.on_action(|_: &Quit, cx| cx.defer(quit_unless_downloading));
    // Quitting from the Dock or by logging out gets here without the Quit
    // action, after CEF has closed its browsers, so it can't ask about
    // downloads: gpui gives no way to say no to it. The webviews are still
    // there and still know their URLs and titles.
    cx.on_app_quit(|cx| {
        browser::finish_session(cx);
        async {}
    })
    .detach();
    // Like Arc, closing the last window quits. A window asks first while
    // something is downloading (`ask_before_closing_the_last`); one that
    // closed regardless still goes through the same way out.
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            quit_unless_downloading(cx);
        }
    })
    .detach();

    startup_mark("set up, opening windows");
    open_first_windows(first, arrivals, cx);
    startup_mark("windows opened");
    updates::start();
    move_to_applications::offer(cx);
    telemetry::start(cx);
    if activate {
        cx.activate(true);
    }
}

/// Asks whether to quit while downloads are still going. None when there is
/// nothing to ask: no downloads, or no window left to ask in. Quit is answer
/// 1, as in [`ask_about_downloads`].
fn ask_to_quit(cx: &mut App) -> Option<futures::channel::oneshot::Receiver<usize>> {
    let running = downloads::Downloads::global(cx).read(cx).list().running();
    let window = cx.active_window().or_else(|| cx.windows().first().copied());
    window.filter(|_| running > 0).and_then(|window| {
        window
            .update(cx, |_, window, cx| ask_about_downloads(window, running, cx))
            .ok()
    })
}

/// Saves the session and quits, with nothing asked.
fn quit_now(cx: &mut App) {
    browser::finish_session(cx);
    cx.quit();
}

/// Quits, after asking if downloads are still going. With no window left
/// to ask in, it quits.
fn quit_unless_downloading(cx: &mut App) {
    let Some(answer) = ask_to_quit(cx) else {
        quit_now(cx);
        return;
    };
    cx.spawn(async move |cx| {
        if answer.await == Ok(1) {
            cx.update(quit_now);
        }
    })
    .detach();
}

fn main() {
    crash::install();

    // Before the log opens: opening it makes the new name's logs folder, and
    // a folder is only moved to where nothing is yet. What the move has to
    // say is logged once the log is open (`logging::early`). While the old
    // app is running nothing has moved, and nothing of the new name's is
    // made, the logs folder included, or it would be in the way next time.
    match brand::move_folders_from_old_name() {
        brand::Moved::Done => {}
        brand::Moved::OldIsRunning => brand::ask_to_quit_the_old_app(),
        brand::Moved::Failed(left) => {
            NOT_MOVED.set(left).ok();
        }
    }

    logging::init();
    dev::warn_if_ignored();
    startup_mark("main");
    prefs::keep_main_profile_default();

    if let Err(error) = extensions::write_core() {
        log::error!("could not set up extensions: {error}");
    }
    extensions::copy_native_hosts();

    let chosen = settings::current();
    startup_mark("files in place");

    // Only a signed release has a stable identity for the Keychain to
    // trust. See docs/release.md before changing who gets this.
    let use_keychain = option_env!("ORBIT_SIGNED_RELEASE").is_some();
    if use_keychain {
        // Before the engine looks for its key and, finding none, makes one.
        if let Some(profile) = brand::profile_dir() {
            keychain::bring_key_over(&profile);
        }
    }

    // 1. At the top of main: load CEF into the process. The real initialization
    //    happens inside run().
    let runtime = match gpui_cef::init(RuntimeOptions {
        // Off by default: an open DevTools port lets any local process drive the
        // browser. ORBIT_DEBUG_PORT=9229 turns it on for development, and a
        // signed release never: see dev.rs.
        remote_debugging_port: dev::var("ORBIT_DEBUG_PORT")
            .ok()
            .and_then(|port| port.parse().ok()),
        // Where CEF writes its log is the launcher's to choose only where
        // development hooks are: see dev.rs.
        log_file: dev::var_os("GPUI_CEF_LOG").map(Into::into),
        // Our own profile: cookies, logins and history persist here. Without
        // it CEF falls back to a directory every CEF app on the Mac shares.
        cache_path: brand::profile_dir(),
        extensions_enabled: true,
        extensions: extensions::enabled_dirs(),
        use_keychain,
        keychain_item: use_keychain.then(keychain::item),
        // Chromium ignores a fake HOME for Downloads, and the smoke test needs
        // a scratch folder.
        download_dir: dev::var_os("ORBIT_DOWNLOAD_DIR")
            .map(Into::into)
            .or_else(|| chosen.downloads_dir.clone()),
        spellcheck_languages: if chosen.languages.is_empty() {
            spelling::languages()
        } else {
            chosen.languages.clone()
        },
        accept_languages: chosen.languages.clone(),
        // `open -a … --args --remote-debugging-port=…` or `--load-extension`
        // would otherwise reach Chromium, and with it every session in the
        // profile. The engine's own switches still go through.
        ignore_command_line: !dev::hooks_allowed(),
        dev_switches: dev::hooks_allowed(),
        ..Default::default()
    }) {
        Ok(runtime) => runtime,
        Err(err) => crash::fail_to_start(&format!("the browser runtime would not load: {err}")),
    };

    startup_mark("the engine is loaded");

    // Hand the closure a clone. Moving the value in would run cef_shutdown() the
    // moment the closure returns, taking the process with it.
    let cef = runtime.clone();
    let arrivals = Arrivals::default();
    listening_for_urls(gpui_platform::application(), arrivals.clone())
        .with_assets(Assets)
        .run(move |cx| {
            // 2. Inside gpui's run loop: the windows, and then the engine.
            guarded(|| launch(&cef, &arrivals, cx));
        });

    // 3. run() returned, so the message loop is done: shut CEF down.
    runtime.shutdown();
}
