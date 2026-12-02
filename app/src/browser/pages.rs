//! Orbit's own pages: what they ask of the browser, and what it tells them.
//!
//! The pages themselves are in `extensions/`. Everything here reaches this
//! file through orbit-core's hidden page, and even so nothing is taken on
//! trust: a setting is checked by `settings.rs`, a download is named by our own
//! key, a command must be in the table, and a page never gives a path.

use std::{collections::VecDeque, time::Duration};

use gpui::{App, Context, Global, InteractiveElement, PathPromptOptions, Window, WindowHandle};
use gpui_cef::DownloadAction;
use serde_json::{json, Value};

use super::{
    extensions::eval_in_core, links::frontmost_window, shared::SharedSpaces, BrowserWindow,
    WindowStart,
};
use crate::{
    actions::{
        command_named, LoadUnpackedExtension, ManageExtensions, ReaderMode, ShowAbout,
        ShowDownloads, ShowExtensions, ShowHistory, ShowPasswords, ShowSettings, ShowSiteInfo,
    },
    default_browser,
    downloads::Downloads,
    extensions::{page_url, MAIN_PROFILE},
    history::{self, History},
    prefs, reader, settings,
    settings::Settings,
    site_settings, sync,
};

/// How many reader articles stay around for Back and Forward.
const MAX_ARTICLES: usize = 16;
/// What an export is called until someone says otherwise.
const EXPORT_NAME: &str = concat!(crate::brand::short_name!(), " Export.json");

/// Articles waiting for their reader page.
#[derive(Default)]
struct Articles {
    next: u64,
    kept: VecDeque<(u64, Value)>,
}

impl Global for Articles {}

impl Articles {
    fn add(&mut self, article: Value) -> u64 {
        self.next += 1;
        self.kept.push_back((self.next, article));
        if self.kept.len() > MAX_ARTICLES {
            self.kept.pop_front();
        }
        self.next
    }

    fn get(&self, id: u64) -> Option<&Value> {
        let found = self.kept.iter().find(|(kept, _)| *kept == id);
        found.map(|(_, article)| article)
    }
}

/// A reader article on its way from the page in this tab.
pub(super) struct ReaderRequest {
    tab: u64,
    /// In every message of the script that was run, and known to nothing else.
    nonce: String,
    pieces: reader::Pieces,
}

fn front_window(cx: &App) -> Option<WindowHandle<BrowserWindow>> {
    let active = cx
        .active_window()
        .and_then(|window| window.downcast::<BrowserWindow>());
    // With another app in front no window is active: the one on top then.
    // macOS can go on listing a window for a while after it has closed.
    active.or_else(|| {
        let front_first = cx.window_stack().unwrap_or_else(|| cx.windows());
        let mut browsers = front_first
            .into_iter()
            .filter_map(|window| window.downcast());
        browsers.find(|window: &WindowHandle<BrowserWindow>| window.read(cx).is_ok())
    })
}

/// The window with Orbit's page `name` in one of its tabs, front first: the
/// one whose page sent a request, since pages don't say which tab they are
/// in. Only if no window has it, the one in front.
fn window_showing(name: &str, cx: &App) -> Option<WindowHandle<BrowserWindow>> {
    let showing = page_url(name).and_then(|url| {
        let front_first = cx.window_stack().unwrap_or_else(|| cx.windows());
        front_first
            .into_iter()
            .filter_map(|window| window.downcast::<BrowserWindow>())
            .find(|window| {
                window
                    .read(cx)
                    .is_ok_and(|this| this.all_tabs().any(|tab| tab.url(cx).starts_with(&url)))
            })
    });
    showing.or_else(|| front_window(cx))
}

/// What the History menu lists as recently closed, to tell when it changes.
#[derive(Default)]
struct ListedClosed(Vec<String>);
impl gpui::Global for ListedClosed {}

/// Puts the front window's closed tabs in the History menu. The menu bar is
/// the app's, not a window's, so this runs whenever a window changes or
/// another comes to the front, and rebuilds the menus only for a new list.
pub(super) fn sync_history_menu(cx: &mut App) {
    let closed = front_window(cx)
        .and_then(|window| window.read(cx).ok())
        .map(|window| window.recently_closed())
        .unwrap_or_default();
    if cx
        .try_global::<ListedClosed>()
        .is_some_and(|listed| listed.0 == closed)
    {
        return;
    }
    log::debug!("history menu: {} recently closed", closed.len());
    cx.set_menus(crate::actions::menus(&closed));
    cx.set_global(ListedClosed(closed));
}

/// Tells a page something. If it is not open nobody hears.
fn post(page: &str, mut state: Value, cx: &App) {
    state["to"] = page.into();
    eval_in_core(&format!("window.__orbitPage?.({state})"), cx);
}

/// Tells the welcome page what an import it started is doing now, so a long
/// one reads as under way rather than stuck. `of` is the import: `import`
/// from a browser on this Mac, or `safari` from Safari's file.
pub(super) fn post_import_step(of: &str, step: &str, cx: &App) {
    post(
        "welcome",
        json!({ of: { "running": true, "step": step } }),
        cx,
    );
}

/// Tells `orbit://downloads` the list as it is now.
pub(crate) fn send_downloads_to_page(downloads: Value, cx: &App) {
    post("downloads", json!({ "downloads": downloads }), cx);
}

fn send_settings(error: Option<String>, cx: &App) {
    let current = settings::current();
    post(
        "settings",
        json!({
            "settings": current.to_json(),
            "choices": settings::choices(),
            "defaultBrowser": default_browser::is_default(),
            "openAtLogin": crate::login_item::is_on(),
            "savesPasswords": gpui_cef::saves_passwords(),
            "usageCounts": crate::telemetry::available(),
            "sites": remembered_sites(),
            "spaces": space_choices(cx),
            "agentSpaces": crate::agent::space_levels(cx),
            "agentTool": crate::agent::tool_path(),
            "error": error,
        }),
        cx,
    );
}

/// The spaces changed. An open Settings page lists them, for its routes.
pub(super) fn send_spaces(cx: &App) {
    post("settings", json!({ "spaces": space_choices(cx) }), cx);
}

/// The spaces a link from another app can be sent to.
fn space_choices(cx: &App) -> Vec<Value> {
    let spaces = SharedSpaces::names(cx).into_iter();
    spaces
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect()
}

/// One row for each thing decided for a site, for Settings to list.
fn remembered_sites() -> Vec<Value> {
    let sites = site_settings::sites();
    let rows = sites.iter().flat_map(|site| {
        site.permissions.iter().map(|permission| {
            json!({
                "host": site.origin,
                "kind": permission.kind,
                "permission": permission.label(),
                "allowed": permission.allowed,
            })
        })
    });
    rows.collect()
}

fn send_welcome(cx: &App) {
    let state = json!({
        "defaultBrowser": default_browser::is_default(),
        "savesPasswords": gpui_cef::saves_passwords(),
        // The question, while there is one to ask; the page leaves the step
        // out otherwise.
        "usageQuestion": crate::telemetry::should_ask().then_some(crate::telemetry::QUESTION),
    });
    post("welcome", state, cx);
}

fn apply_privacy(cx: &App) {
    let current = settings::current();
    let wanted = json!({
        "blockThirdPartyCookies": current.block_third_party_cookies,
        "doNotTrack": current.do_not_track,
    });
    eval_in_core(&format!("window.__orbitPrivacy?.({wanted})"), cx);
}

/// The hidden page is up: what had to wait for it can go ahead.
fn on_core_ready(cx: &mut App) {
    apply_privacy(cx);
    refresh_history(MAIN_PROFILE, cx);
    // A first run's window has waited for this: its page can load now. The
    // page says when it is done, and only then is the profile through it.
    if let Some(handle) = front_window(cx) {
        handle
            .update(cx, |this, window, cx| {
                if this.is_onboarding() {
                    this.show_welcome(window, cx)
                }
            })
            .ok();
    }
}

/// What the hidden page said that the extensions hub does not deal with
/// itself. The hub has checked that it came from there.
pub(super) fn on_core_message(message: &Value, cx: &mut App) {
    if message["ready"] == true {
        on_core_ready(cx);
    } else if let Some(error) = message["privacyError"].as_str() {
        log::warn!("could not apply privacy settings: {error}");
    } else if message.get("page").is_some() {
        on_page_request(&message["page"], cx);
    }
}

/// What a profile's hidden page found in that profile's history.
pub(super) fn on_history(profile: &str, found: &Value, cx: &mut App) {
    let found = history::parse(found);
    log::debug!("history: {} pages from profile {profile:?}", found.len());
    History::global(cx).update(cx, |history, cx| history.add(profile, found, cx));
}

/// Asks a profile's hidden page for its recent history, unless it just was.
pub(super) fn refresh_history(profile: &str, cx: &mut App) {
    History::global(cx).update(cx, |history, cx| history.refresh(profile, cx));
}

fn on_page_request(request: &Value, cx: &mut App) {
    let page = request["page"].as_str().unwrap_or_default();
    let action = request["action"].as_str().unwrap_or_default();
    match (page, action) {
        ("settings", "load") => send_settings(None, cx),
        ("settings", "set") => change_setting(request, cx),
        ("settings", "agent-access") => {
            let error = crate::agent::set_space_level(request, cx).err();
            send_settings(error, cx);
        }
        ("settings", "pick-downloads") => pick_downloads_folder(cx),
        ("settings", "passwords") => run_command("Passwords", cx),
        // For testing without a pointer: gpui draws the strip, so nothing
        // that drives the pages can press its buttons.
        // For testing without a keyboard: any command of the command bar, by
        // name. No page of the browser's sends this.
        ("dev", "command") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some() => {
            run_command(request["name"].as_str().unwrap_or_default(), cx)
        }
        // Every window closed as its close button would, the one with a tab
        // at `last` after the others: the one left behind to come back.
        ("dev", "close-windows") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some() => {
            let last = request["last"].as_str().unwrap_or_default();
            let has_it = |window: &gpui::AnyWindowHandle| {
                let window = window.downcast::<BrowserWindow>();
                window
                    .and_then(|window| window.read(cx).ok())
                    .is_some_and(|window| {
                        !window.is_private() && window.all_tabs().any(|tab| tab.url(cx) == last)
                    })
            };
            let mut windows = cx.windows();
            windows.sort_by_key(has_it);
            for handle in windows {
                handle
                    .update(cx, |_, window, _| window.remove_window())
                    .ok();
            }
        }
        // A tab in the window in front, with no page having to be clicked.
        ("dev", "open") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some() => {
            let url = request["url"].as_str().unwrap_or_default().to_string();
            if let Some(handle) = front_window(cx) {
                handle
                    .update(cx, |this, window, cx| this.open_tab(url, window, cx))
                    .ok();
            }
        }
        // The tab a launch after a crash brought back asleep, woken as a
        // click on it would.
        ("dev", "wake") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some() => {
            if let Some(handle) = front_window(cx) {
                handle
                    .update(cx, |this, window, cx| this.wake_asleep_tab(window, cx))
                    .ok();
            }
        }
        // And the dialog New Space puts up, filled in and answered.
        ("dev", "space-answer") if crate::dev::var_os("ORBIT_DEV_COMMANDS").is_some() => {
            if let Some(handle) = front_window(cx) {
                handle
                    .update(cx, |this, _, cx| this.dev_answer_space_dialog(cx))
                    .ok();
            }
        }
        ("dev", "password-answer") if crate::dev::var_os("ORBIT_DEV_PASSWORD_ANSWER").is_some() => {
            let answer = request["answer"].as_str().unwrap_or_default().to_string();
            if let Some(handle) = front_window(cx) {
                handle
                    .update(cx, |this, _, cx| {
                        this.dev_answer_password_prompt(&answer, cx)
                    })
                    .ok();
            }
        }
        ("settings", "export") => export(cx),
        ("settings", "import") => import(cx),
        ("settings" | "welcome", "default-browser") => {
            crate::system::make_default_browser(cx);
            send_settings(None, cx);
            send_welcome(cx);
        }
        ("settings", "open-at-login") => {
            let on = request["on"].as_bool().unwrap_or(false);
            let error = crate::login_item::set(on)
                .err()
                .map(|error| format!("Could not change opening at login: {error}"));
            send_settings(error, cx);
        }
        ("settings", "site-forget") => {
            let origin = request["host"].as_str().unwrap_or_default();
            let kind = request["kind"].as_str().unwrap_or_default();
            site_settings::revoke(origin, kind, cx);
            send_settings(None, cx);
        }
        ("settings", "history-cleared") => clear_own_history(request["hours"].as_u64(), cx),
        ("settings" | "history", "history-changed") => {
            History::global(cx).update(cx, |history, cx| history.reload(cx));
        }
        ("about", "notices") => show_notice(request["which"].as_str().unwrap_or_default(), cx),
        ("downloads", _) => on_downloads_request(action, request, cx),
        ("reader", "load") => {
            let id = request["id"].as_u64();
            let article = id.and_then(|id| cx.try_global::<Articles>()?.get(id));
            post("reader", json!({ "id": id, "article": article }), cx);
        }
        ("welcome", "load") => send_welcome(cx),
        ("welcome", "import-scan" | "import-run") => on_import_request(action, request, cx),
        ("welcome", "import-safari") => import_safari(cx),
        ("welcome", "finish") => {
            // Only a yes counts as one, as for usage counts.
            let block_ads = request["ads"] == true;
            if let Some(handle) = front_window(cx) {
                handle
                    .update(cx, |this, window, cx| {
                        this.finish_welcome(block_ads, window, cx)
                    })
                    .ok();
            }
        }
        ("welcome", "usage") => {
            // Only a yes counts as one: anything else is a no.
            crate::telemetry::answer(request["agreed"] == true, cx);
            send_welcome(cx);
        }
        _ => log::warn!("unknown request from {page}: {action}"),
    }
}

/// Moving in from another browser, for the onboarding page. A scan lists
/// each browser profile found and what it has; a run imports what was picked
/// and says how it went. Both read off the main thread.
fn on_import_request(action: &str, request: &Value, cx: &mut App) {
    if action == "import-scan" {
        cx.spawn(async move |cx| {
            let (sources, icons) = cx
                .background_executor()
                .spawn(async {
                    let sources = crate::browser_import::scan();
                    let icons = crate::browser_import::icons(&sources);
                    (sources, icons)
                })
                .await;
            let sources = sources.iter().map(|source| {
                let mut row = source.to_json();
                row["icon"] = json!(icons.get(source.browser.key));
                row
            });
            let sources: Vec<Value> = sources.collect();
            cx.update(|cx| post("welcome", json!({ "import": { "sources": sources } }), cx));
        })
        .detach();
        return;
    }
    let choice = crate::browser_import::Choice::from_request(request);
    let Some(handle) = window_showing("welcome", cx) else {
        let error = "Open a browser window first.";
        post("welcome", json!({ "import": { "error": error } }), cx);
        return;
    };
    let Ok(task) = handle.update(cx, |this, _, cx| this.run_import(choice, cx)) else {
        // The page turned its button off: it hears why.
        let error = "The window closed.";
        post("welcome", json!({ "import": { "error": error } }), cx);
        return;
    };
    post("welcome", json!({ "import": { "running": true } }), cx);
    cx.spawn(async move |cx| {
        let result = task.await;
        // No welcome page left to say how it went, onboarding being done:
        // what went wrong is said in the browser instead.
        let trouble = match &result {
            Ok(done) => done["warnings"][0].as_str().map(str::to_string),
            Err(error) => Some(error.clone()),
        };
        let reply = match result {
            Ok(done) => json!({ "import": { "done": done } }),
            Err(error) => json!({ "import": { "error": error } }),
        };
        cx.update(|cx| {
            if let Some(why) = trouble.filter(|_| window_showing("welcome", cx).is_none()) {
                let text = format!("The import didn't all come over: {why}");
                if let Some(front) = front_window(cx) {
                    front
                        .update(cx, |this, _, cx| this.show_toast(text, cx))
                        .ok();
                }
            }
            post("welcome", reply, cx);
        });
    })
    .detach();
}

/// Safari's export, for the onboarding page: the user picks the .zip Safari
/// saved, and it is read off the main thread. Only this chooser names the
/// file, so no page can. Closing it unpicked puts the page back as it was.
fn import_safari(cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Import".into()),
    });
    cx.spawn(async move |cx| {
        let file = match picked.await {
            Ok(Ok(Some(files))) => files.into_iter().next(),
            _ => None,
        };
        let Some(file) = file else {
            cx.update(|cx| post("welcome", json!({ "safari": {} }), cx));
            return;
        };
        let task = cx.update(|cx| {
            let handle = window_showing("welcome", cx).ok_or("Open a browser window first.")?;
            let task = handle
                .update(cx, |this, _, cx| this.run_safari_import(file, cx))
                .map_err(|_| "The window closed.")?;
            post("welcome", json!({ "safari": { "running": true } }), cx);
            Ok::<_, &str>(task)
        });
        let reply = match task {
            Ok(task) => match task.await {
                Ok(done) => json!({ "safari": { "done": done } }),
                Err(error) => json!({ "safari": { "error": error } }),
            },
            Err(error) => json!({ "safari": { "error": error } }),
        };
        cx.update(|cx| post("welcome", reply, cx));
    })
    .detach();
}

/// Chromium has cleared Main's history. Clear the Downloads list and Main's
/// imported history for the same period. Zero hours means all time.
fn clear_own_history(hours: Option<u64>, cx: &mut App) {
    let hours = hours.unwrap_or(0);
    let span = (hours > 0).then(|| Duration::from_secs(hours.saturating_mul(3600)));
    Downloads::global(cx).update(cx, |downloads, cx| {
        downloads.forget_finished_within(span, cx)
    });
    cx.background_executor()
        .spawn(async move { crate::browser_import::history::clear_within(MAIN_PROFILE, span) })
        .detach();
}

fn change_setting(request: &Value, cx: &mut App) {
    let key = request["key"].as_str().unwrap_or_default();
    match settings::current().with_change(key, &request["value"]) {
        Ok(changed) => {
            if changed.app_icon != settings::current().app_icon {
                crate::app_icon::apply(&changed.app_icon);
            }
            settings::set(changed);
            apply_privacy(cx);
            if key == "usage_counts" {
                crate::telemetry::send_due(cx);
            }
            if key == "agents" {
                crate::agent::apply_setting(cx);
            }
            send_settings(None, cx);
        }
        Err(error) => send_settings(Some(error), cx),
    }
}

fn on_downloads_request(action: &str, request: &Value, cx: &mut App) {
    let downloads = Downloads::global(cx);
    if action == "load" {
        let list = downloads.read(cx).list().to_page();
        send_downloads_to_page(list, cx);
        return;
    }
    if action == "forget-finished" {
        downloads.update(cx, |downloads, cx| downloads.forget_finished(cx));
        return;
    }
    let Some(key) = request["key"].as_u64() else {
        return;
    };
    let control = |action| {
        move |downloads: &mut Downloads, cx: &mut Context<Downloads>| {
            downloads.control(key, action, cx)
        }
    };
    match action {
        "pause" => downloads.update(cx, control(DownloadAction::Pause)),
        "resume" => downloads.update(cx, control(DownloadAction::Resume)),
        "cancel" => downloads.update(cx, control(DownloadAction::Cancel)),
        "reveal" => downloads.read(cx).reveal(key, cx),
        "open" => downloads.read(cx).open(key, cx),
        "forget" => downloads.update(cx, |downloads, cx| downloads.forget(key, cx)),
        _ => log::warn!("unknown request from Downloads: {action}"),
    }
}

/// Runs a command from the table, in the window in front.
fn run_command(name: &str, cx: &mut App) {
    let Some(command) = command_named(name) else {
        log::warn!("a page asked for a command that does not exist: {name}");
        return;
    };
    log::info!("command: {name}");
    match front_window(cx) {
        Some(handle) => {
            handle
                .update(cx, |_, window, cx| {
                    window.dispatch_action((command.action)(), cx)
                })
                .ok();
        }
        // With every window closed, as the menu bar would send it.
        None => cx.dispatch_action(&*(command.action)()),
    }
}

/// The notices xtask puts in the bundle's `Contents/Resources`, by the name
/// the About page asks for each by. Nothing else can be asked for.
fn notice_file(which: &str) -> Option<&'static str> {
    match which {
        "third-party" => Some("THIRD_PARTY_NOTICES.txt"),
        "chromium" => Some("CREDITS.html"),
        _ => None,
    }
}

/// Opens a notice in a tab of the window in front, as a file: Chromium
/// shows both kinds, and they are the bundle's own, never a page's.
fn show_notice(which: &str, cx: &mut App) {
    let Some(name) = notice_file(which) else {
        log::warn!("the About page asked for a notice that does not exist: {which}");
        return;
    };
    // `Contents/MacOS/orbit-browser` to `Contents/Resources`.
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("Resources").join(name)))
        .filter(|path| path.is_file());
    let Some(handle) = front_window(cx) else {
        return;
    };
    handle
        .update(cx, |this, window, cx| match path {
            Some(path) => this.open_tab(super::links::file_url(&path), window, cx),
            None => this.show_toast(format!("This build has no {name}"), cx),
        })
        .ok();
}

/// Only this picker sets the downloads folder, so no page can name one.
fn pick_downloads_folder(cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Choose".into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(folders))) = picked.await else {
            return;
        };
        let Some(folder) = folders.into_iter().next() else {
            return;
        };
        cx.update(|cx| {
            settings::set(Settings {
                downloads_dir: Some(folder),
                ..(*settings::current()).clone()
            });
            send_settings(None, cx);
        });
    })
    .detach();
}

fn toast(text: &'static str, cx: &mut App) {
    if let Some(handle) = front_window(cx) {
        handle
            .update(cx, |this, _, cx| this.show_toast(text, cx))
            .ok();
    }
}

fn export(cx: &mut App) {
    let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, Into::into);
    let picked = cx.prompt_for_new_path(&home, Some(EXPORT_NAME));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = picked.await else {
            return;
        };
        let file = sync::export(prefs::portable(), &settings::current());
        let written = cx
            .background_executor()
            .spawn(async move { prefs::write_atomic(&path, file.to_string().as_bytes()) })
            .await;
        cx.update(|cx| match written {
            Ok(()) => toast("Exported", cx),
            Err(error) => {
                log::warn!("could not export: {error}");
                send_settings(Some("That file could not be written".into()), cx);
            }
        });
    })
    .detach();
}

fn read_export(path: &std::path::Path) -> Result<String, String> {
    let unreadable = |_| "That file could not be read".to_string();
    let length = std::fs::metadata(path).map_err(unreadable)?.len();
    if !sync::is_reasonable_size(length) {
        return Err(concat!(
            "That file is too big to be an export from ",
            crate::brand::short_name!()
        )
        .into());
    }
    std::fs::read_to_string(path).map_err(unreadable)
}

fn import(cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Import".into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(files))) = picked.await else {
            return;
        };
        let Some(file) = files.into_iter().next() else {
            return;
        };
        let text = cx
            .background_executor()
            .spawn(async move { read_export(&file) })
            .await;
        cx.update(|cx| {
            let imported = text.and_then(|text| sync::parse(&text, &settings::current()));
            match imported {
                Ok(imported) => finish_import(imported, cx),
                Err(error) => send_settings(Some(error), cx),
            }
        });
    })
    .detach();
}

/// Settings come from the Settings window, which is not a browser window, so
/// the spaces and pins go to the person's own browser window in front: not a
/// private window or an agent's, neither of which saves its sidebar, so what
/// came would be shown there and never kept. With none of the person's own
/// open, nothing is changed, settings included, and the page says why.
fn finish_import(imported: sync::Imported, cx: &mut App) {
    let Some(handle) = frontmost_window(cx) else {
        send_settings(
            Some("Open one of your own windows, not a private one, to import into".into()),
            cx,
        );
        return;
    };
    let refused = handle
        .read(cx)
        .map(|this| this.refuses_import())
        .unwrap_or(Some("The window closed."));
    if let Some(why) = refused {
        send_settings(Some(why.trim_end_matches('.').to_string()), cx);
        return;
    }
    settings::set(imported.settings);
    apply_privacy(cx);
    send_settings(None, cx);
    let sync::Imported {
        spaces, favorites, ..
    } = imported;
    handle
        .update(cx, |this, _, cx| {
            this.add_imported(spaces, favorites, cx);
            this.show_toast("Imported", cx);
        })
        .ok();
}

/// Orbit's pages talk to a hidden page in the main profile, which a private
/// window's pages cannot reach, so they open in a normal window. So do those
/// asked for in an agent's window: they are the person's, with what every
/// space has seen and what agents may do, and no agent's to read.
pub(super) fn show_outside_private(url: String, cx: &mut App) {
    let Some(handle) = frontmost_window(cx).or_else(|| super::links::bring_back(cx)) else {
        crate::open_window(WindowStart::urls(vec![url]), cx);
        return;
    };
    handle
        .update(cx, |this, window, cx| {
            window.activate_window();
            this.show_page(url, window, cx);
        })
        .ok();
}

impl BrowserWindow {
    /// The shortcuts and commands that open Orbit's pages.
    pub(super) fn on_page_actions<E: InteractiveElement>(element: E, cx: &mut Context<Self>) -> E {
        element
            .on_action(cx.listener(|this, _: &ShowAbout, window, cx| {
                this.open_own_page("about", window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ShowSettings, window, cx| this.open_settings(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowHistory, window, cx| {
                this.open_own_page("history", window, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowDownloads, window, cx| {
                this.open_own_page("downloads", window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ShowPasswords, window, cx| this.open_passwords(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ReaderMode, _, cx| this.start_reader(cx)))
            .on_action(cx.listener(|this, _: &ManageExtensions, _, cx| this.manage_extensions(cx)))
            .on_action(
                cx.listener(|this, _: &ShowSiteInfo, window, cx| this.open_site_info(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowExtensions, _, cx| this.toggle_extensions_list(cx)),
            )
            .on_action(cx.listener(|this, _: &LoadUnpackedExtension, _, cx| this.load_unpacked(cx)))
    }

    /// Shows the settings, in their own window over this one.
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = page_url("settings") else {
            return self.open_own_page("settings", window, cx);
        };
        let around = (
            window.bounds(),
            window.display(cx).map(|display| display.id()),
        );
        // Not from in here: opening a window while this one is being
        // updated is one window too many for gpui to hold at once.
        // Dev tool: ORBIT_DEV_SETTINGS=<tab> opens them on that tab.
        let url = match crate::dev::var("ORBIT_DEV_SETTINGS") {
            Ok(tab) if tab.bytes().all(|byte| byte.is_ascii_lowercase()) => format!("{url}#{tab}"),
            _ => url,
        };
        cx.defer(move |cx| super::settings_window::show(url, Some(around), cx));
    }

    /// Shows `orbit://<name>`, in the tab already on it if there is one.
    pub(super) fn open_own_page(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match page_url(name) {
            Some(url) if self.is_private() || self.is_agent() => {
                cx.defer(move |cx| show_outside_private(url, cx))
            }
            Some(url) => self.show_page(url, window, cx),
            None => self.show_toast(format!("There is no {}://{name}", crate::brand::SCHEME), cx),
        }
    }

    /// Asks the page in this tab for its article.
    fn start_reader(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let (id, url) = (tab.id, tab.url(cx));
        // The reader page lives in the main profile, out of reach from here,
        // and sending the article elsewhere would take it out of the window.
        if self.is_private() {
            self.show_toast("Reader mode is not available in private windows", cx);
            return;
        }
        // Its page is one of Orbit's own, which an agent's window never has.
        if self.is_agent() {
            self.show_toast("Reader mode is not available in an agent's window", cx);
            return;
        }
        if !url.starts_with("https://") && !url.starts_with("http://") {
            self.show_toast("Reader mode is for web pages", cx);
            return;
        }
        let nonce = crate::page_channel::new_token();
        let script = reader::script(&nonce);
        self.reader = Some(ReaderRequest {
            tab: id,
            nonce,
            pieces: Default::default(),
        });
        self.with_page(cx, |page| page.eval(&script));
    }

    /// A message from a page. Only the article that was asked for, from the
    /// tab it was asked of, is taken. Even that is only as good as the page.
    pub(super) fn on_orbit_page_message(
        &mut self,
        tab_id: u64,
        message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(piece) = message.strip_prefix(reader::MESSAGE_PREFIX) else {
            return;
        };
        let Some(request) = self.reader.as_mut().filter(|request| request.tab == tab_id) else {
            return;
        };
        let Some(piece) = piece
            .strip_prefix(request.nonce.as_str())
            .and_then(|piece| piece.strip_prefix(':'))
        else {
            return;
        };
        let finished = match request.pieces.add(piece) {
            Ok(None) => return,
            Ok(Some(text)) => Some(text),
            Err(()) => None,
        };
        self.reader = None;
        let tab = self.all_tabs().find(|tab| tab.id == tab_id);
        let page = tab.and_then(|tab| tab.webview.clone());
        let own_profile = tab.is_some_and(|tab| tab.profile.is_some());
        let url = tab.map(|tab| tab.url(cx)).unwrap_or_default();
        let article = finished.and_then(|text| reader::article(&text, &url));
        let (Some(page), Some(article)) = (page, article) else {
            self.show_toast("There is no article on this page", cx);
            return;
        };
        let articles = cx.default_global::<Articles>();
        let id = articles.add(article);
        let Some(address) = page_url(&format!("reader?id={id}")) else {
            return;
        };
        // A tab's page stays in its profile, and the reader page only works
        // in the main one, so a Space with its own profile gets a new tab.
        if own_profile {
            self.open_tab(address, window, cx);
        } else {
            page.read(cx).load_url(&address);
        }
    }

    /// Adds favorites to the space showing, but not ones it has already.
    fn add_imported_favorites(&mut self, pins: Vec<prefs::SavedPin>, cx: &mut Context<Self>) {
        for pin in pins {
            if self.space().favorites.iter().any(|tab| tab.url == pin.url) {
                continue;
            }
            let id = self.add_tab(pin.url, pin.title, "world", true);
            if let Some(tab) = self.tab_mut(id) {
                if pin.profile.is_some() {
                    tab.profile = pin.profile;
                }
                tab.name = pin.name;
            }
            self.move_to_favorites(id, usize::MAX, cx);
        }
    }

    /// Adds what a file brought: spaces that are new, and pins not already
    /// there. Nothing here is taken away.
    pub(super) fn add_imported(
        &mut self,
        spaces: Vec<prefs::SavedSpace>,
        favorites: Vec<prefs::SavedPin>,
        cx: &mut Context<Self>,
    ) {
        let showing = self.current;
        for saved in spaces {
            let found = self
                .spaces
                .iter()
                .position(|space| space.name == saved.name);
            self.current = found.unwrap_or_else(|| {
                self.spaces.push(super::Space {
                    id: crate::prefs::new_space_id(),
                    name: saved.name,
                    icon: saved.icon,
                    theme: saved.theme,
                    tabs: Vec::new(),
                    favorites: Vec::new(),
                    last_active: None,
                    pins_collapsed: saved.pins_collapsed,
                    folders: super::folders::saved_folders(&saved.folders),
                    profile: saved.profile,
                });
                self.spaces.len() - 1
            });
            // Into a space that was here, folders of the same name are one.
            let folders = self.merge_imported_folders(&saved.folders);
            for pin in saved.pins {
                if !self.tabs().iter().any(|tab| tab.url == pin.url) {
                    let folder = pin.folder.and_then(|id| folders.get(&id).copied());
                    let id = self.add_tab(pin.url, pin.title, "world", true);
                    if let Some(tab) = self.tab_mut(id) {
                        tab.folder = folder;
                        tab.name = pin.name;
                    }
                }
            }
            self.settle_pins();
            self.add_imported_favorites(saved.favorites, cx);
        }
        // A file from before each space had its own.
        for pin in favorites {
            self.current = self.favorite_home(pin.profile.as_deref());
            self.add_imported_favorites(vec![pin], cx);
        }
        self.current = showing;
        self.save_spaces(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_about_page_can_ask_for_the_two_notices_only() {
        assert_eq!(notice_file("third-party"), Some("THIRD_PARTY_NOTICES.txt"));
        assert_eq!(notice_file("chromium"), Some("CREDITS.html"));
        assert_eq!(notice_file("../../etc/passwd"), None);
    }

    #[test]
    fn only_the_latest_articles_are_kept() {
        let mut articles = Articles::default();
        let first = articles.add(json!(1));
        assert_eq!(articles.get(first), Some(&json!(1)));
        let mut last = first;
        for number in 0..MAX_ARTICLES {
            last = articles.add(json!(number));
        }
        assert_eq!(articles.get(first), None);
        assert!(articles.get(last).is_some());
        assert_eq!(articles.get(0), None);
    }
}
