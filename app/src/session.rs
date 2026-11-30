//! The session file: what was open, so it can come back after a quit or a
//! crash. This is only the format and the file. Taking a window's state and
//! putting it back is in `browser/session.rs`.
//!
//! Reading never fails. Whatever cannot be understood, from a newer version or
//! a damaged file, is left out and the rest is restored.

use std::{
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};

/// What this build writes.
const VERSION: u64 = 1;
/// How many closed tabs each window keeps for Cmd-Shift-T across a quit.
const CLOSED_KEPT: usize = 100;
/// How much of a window's title strip has to be on a display, in points, for
/// it to come back where it was. Less and it could not be dragged.
const MIN_VISIBLE: (f32, f32) = (120., 30.);

/// Seconds since the epoch, which survive a restart where an `Instant` does
/// not.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A Today tab.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    /// What it was renamed to, if it was.
    pub name: Option<String>,
    /// When it was last showing, in seconds since the epoch.
    pub last_used: u64,
    /// The profile it was in, `Some(None)` being Main. `None` if the file is
    /// older than that, and it takes its space's.
    pub profile: Option<Option<String>>,
}

/// A tab that a window points at. Pins and favorites live in the preferences,
/// so they are named by where they are pinned; tab ids do not outlast a run.
#[derive(Debug, Clone, PartialEq)]
pub enum TabRef {
    /// A place in the space's Today list.
    Today(usize),
    Pin(String),
    Favorite(String),
}

impl TabRef {
    fn to_json(&self) -> Value {
        match self {
            Self::Today(index) => json!({ "today": index }),
            Self::Pin(url) => json!({ "pin": url }),
            Self::Favorite(url) => json!({ "favorite": url }),
        }
    }

    fn from_json(value: &Value) -> Option<Self> {
        if let Some(index) = value.get("today").and_then(Value::as_u64) {
            return Some(Self::Today(index as usize));
        }
        // As the pins they point at are read: see `prefs::read_pins`.
        let current = crate::extensions::current_address;
        if let Some(url) = value.get("pin").and_then(Value::as_str) {
            return Some(Self::Pin(current(url)));
        }
        let url = value.get("favorite").and_then(Value::as_str)?;
        Some(Self::Favorite(current(url)))
    }
}

/// Two tabs that showed side by side.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedSplit {
    pub left: TabRef,
    pub right: TabRef,
    /// How much of the width the left one had, from 0 to 1.
    pub share: f32,
    /// Whether the two shared the right one's row in the sidebar.
    pub row_is_right: bool,
}

impl SavedSplit {
    fn to_json(&self) -> Value {
        json!({
            "left": self.left.to_json(),
            "right": self.right.to_json(),
            "share": self.share,
            "row_is_right": self.row_is_right,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            left: TabRef::from_json(value.get("left")?)?,
            right: TabRef::from_json(value.get("right")?)?,
            share: number(value, "share")
                .filter(|share| share.is_finite())
                .unwrap_or(0.5),
            row_is_right: value.get("row_is_right").and_then(Value::as_bool) == Some(true),
        })
    }
}

/// What a window had in one space.
#[derive(Debug, Clone, PartialEq)]
pub struct SpaceTabs {
    pub space: u64,
    /// Which of its tabs showed together.
    pub splits: Vec<SavedSplit>,
    pub today: Vec<SavedTab>,
    /// The tab showing when the window last left the space.
    pub last_active: Option<TabRef>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

impl WindowMode {
    fn name(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Maximized => "maximized",
            Self::Fullscreen => "fullscreen",
        }
    }

    fn from_name(name: Option<&str>) -> Self {
        match name {
            Some("maximized") => Self::Maximized,
            Some("fullscreen") => Self::Fullscreen,
            _ => Self::Windowed,
        }
    }
}

/// A rectangle on the screen, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    fn overlap(&self, other: &Rect) -> (f32, f32) {
        let width = (self.x + self.width).min(other.x + other.width) - self.x.max(other.x);
        let height = (self.y + self.height).min(other.y + other.height) - self.y.max(other.y);
        (width, height)
    }
}

/// Where a window was. gpui gives a window's bounds relative to its display,
/// so they mean nothing without it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub bounds: Rect,
    pub mode: WindowMode,
    pub display: Option<u64>,
}

/// Whether a window at `bounds` can be reached on `display`, which can have
/// changed size since it was there. The top is what counts: it is what the
/// window is dragged by.
pub fn reachable(bounds: &Rect, display: &Rect) -> bool {
    let strip = Rect {
        height: MIN_VISIBLE.1,
        ..*bounds
    };
    let (width, height) = strip.overlap(display);
    width >= MIN_VISIBLE.0 && height >= MIN_VISIBLE.1
}

/// `bounds` no larger than `screen`, and moved onto it where it hangs off:
/// so a window opens whole on a display smaller than the one it was sized
/// on, and clear of the Dock and the menu bar when `screen` is the part of
/// the display they leave.
pub fn fit(bounds: &Rect, screen: &Rect) -> Rect {
    let width = bounds.width.min(screen.width);
    let height = bounds.height.min(screen.height);
    Rect {
        x: bounds.x.min(screen.x + screen.width - width).max(screen.x),
        y: bounds
            .y
            .min(screen.y + screen.height - height)
            .max(screen.y),
        width,
        height,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClosedTab {
    pub url: String,
    pub title: String,
}

/// One window, as it was.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedWindow {
    pub placement: Option<Placement>,
    /// The space showing, by id.
    pub current_space: Option<u64>,
    /// The tab showing.
    pub active: Option<TabRef>,
    pub spaces: Vec<SpaceTabs>,
    /// Most recent last, for Cmd-Shift-T.
    pub closed: Vec<ClosedTab>,
}

impl SavedWindow {
    /// Whether there is anything to bring back. A window with nothing in it
    /// opens like a new one.
    pub fn has_tabs(&self) -> bool {
        self.active.is_some() || self.spaces.iter().any(|space| !space.today.is_empty())
    }

    /// Whether it is worth opening: with every tab closed, what was closed
    /// can still be reopened.
    pub fn worth_restoring(&self) -> bool {
        self.has_tabs() || !self.closed.is_empty()
    }
}

/// A tab that was dragged out of its window, into a little one of its own.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedLittle {
    pub tab: SavedTab,
    pub placement: Option<Placement>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    /// The last run saved this on its way out, rather than dying mid-run.
    pub clean_exit: bool,
    pub windows: Vec<SavedWindow>,
    /// The tabs out in little windows.
    pub little: Vec<SavedLittle>,
}

impl Default for Session {
    /// A first launch: no windows, and nothing that went wrong.
    fn default() -> Self {
        Self {
            clean_exit: true,
            windows: Vec::new(),
            little: Vec::new(),
        }
    }
}

fn number(value: &Value, key: &str) -> Option<f32> {
    let number = value.get(key)?.as_f64()? as f32;
    number.is_finite().then_some(number)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

pub(crate) fn placement_to_json(placement: &Placement) -> Value {
    let bounds = &placement.bounds;
    json!({
        "x": bounds.x,
        "y": bounds.y,
        "width": bounds.width,
        "height": bounds.height,
        "mode": placement.mode.name(),
        "display": placement.display,
    })
}

pub(crate) fn placement_from_json(value: &Value) -> Option<Placement> {
    let bounds = Rect {
        x: number(value, "x")?,
        y: number(value, "y")?,
        width: number(value, "width").filter(|width| *width > 0.)?,
        height: number(value, "height").filter(|height| *height > 0.)?,
    };
    let mode = WindowMode::from_name(value.get("mode").and_then(Value::as_str));
    let display = value.get("display").and_then(Value::as_u64);
    Some(Placement {
        bounds,
        mode,
        display,
    })
}

fn tab_from_json(value: &Value) -> Option<SavedTab> {
    let url = value.get("url")?.as_str().filter(|url| !url.is_empty())?;
    Some(SavedTab {
        // One of the browser's own pages, saved before its id was fixed.
        url: crate::extensions::current_address(url),
        title: text(value, "title"),
        name: Some(text(value, "name")).filter(|name| !name.is_empty()),
        last_used: value
            .get("last_used")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        profile: value
            .get("profile")
            .map(|profile| profile.as_str().map(str::to_string)),
    })
}

fn tab_to_json(tab: &SavedTab) -> Value {
    let mut saved = json!({ "url": tab.url, "title": tab.title, "last_used": tab.last_used });
    if let Some(profile) = &tab.profile {
        saved["profile"] = json!(profile);
    }
    if let Some(name) = &tab.name {
        saved["name"] = json!(name);
    }
    saved
}

fn space_to_json(space: &SpaceTabs) -> Value {
    let today: Vec<_> = space.today.iter().map(tab_to_json).collect();
    json!({
        "space": space.space,
        "today": today,
        "last_active": space.last_active.as_ref().map(TabRef::to_json),
        "splits": space.splits.iter().map(SavedSplit::to_json).collect::<Vec<_>>(),
    })
}

fn space_from_json(value: &Value) -> Option<SpaceTabs> {
    Some(SpaceTabs {
        space: value.get("space")?.as_u64()?,
        today: list(value, "today")
            .iter()
            .filter_map(tab_from_json)
            .collect(),
        last_active: value.get("last_active").and_then(TabRef::from_json),
        splits: list(value, "splits")
            .iter()
            .filter_map(SavedSplit::from_json)
            .collect(),
    })
}

fn window_to_json(window: &SavedWindow) -> Value {
    let spaces: Vec<_> = window.spaces.iter().map(space_to_json).collect();
    let kept_from = window.closed.len().saturating_sub(CLOSED_KEPT);
    let closed: Vec<_> = window.closed[kept_from..]
        .iter()
        .map(|tab| json!({ "url": tab.url, "title": tab.title }))
        .collect();
    json!({
        "placement": window.placement.as_ref().map(placement_to_json),
        "current_space": window.current_space,
        "active": window.active.as_ref().map(TabRef::to_json),
        "spaces": spaces,
        "closed": closed,
    })
}

fn window_from_json(value: &Value) -> Option<SavedWindow> {
    value.is_object().then(|| SavedWindow {
        placement: value.get("placement").and_then(placement_from_json),
        current_space: value.get("current_space").and_then(Value::as_u64),
        active: value.get("active").and_then(TabRef::from_json),
        spaces: list(value, "spaces")
            .iter()
            .filter_map(space_from_json)
            .collect(),
        closed: list(value, "closed")
            .iter()
            .filter_map(|tab| {
                let saved = tab_from_json(tab)?;
                Some(ClosedTab {
                    url: saved.url,
                    title: saved.title,
                })
            })
            .collect(),
    })
}

fn little_to_json(little: &SavedLittle) -> Value {
    json!({
        "tab": tab_to_json(&little.tab),
        "placement": little.placement.as_ref().map(placement_to_json),
    })
}

fn little_from_json(value: &Value) -> Option<SavedLittle> {
    Some(SavedLittle {
        tab: value.get("tab").and_then(tab_from_json)?,
        placement: value.get("placement").and_then(placement_from_json),
    })
}

/// The session as JSON.
pub fn to_json(session: &Session) -> Value {
    let windows: Vec<_> = session.windows.iter().map(window_to_json).collect();
    let little: Vec<_> = session.little.iter().map(little_to_json).collect();
    json!({
        "version": VERSION,
        "clean_exit": session.clean_exit,
        "windows": windows,
        "little": little,
    })
}

/// What can be understood of a session. Fields a newer version added are
/// ignored; a file without the mark of a clean exit is taken to have had one,
/// as there is no telling.
pub fn from_json(value: &Value) -> Session {
    let version = value.get("version").and_then(Value::as_u64);
    if version.is_some_and(|version| version > VERSION) {
        log::warn!("the session file is from a newer Orbit; restoring what can be read");
    }
    Session {
        clean_exit: value
            .get("clean_exit")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        windows: list(value, "windows")
            .iter()
            .filter_map(window_from_json)
            .collect(),
        little: list(value, "little")
            .iter()
            .filter_map(little_from_json)
            .collect(),
    }
}

fn path() -> Option<PathBuf> {
    Some(crate::prefs::profile_dir()?.join("session.json"))
}

/// The session the last run left, for the launch that is going to run: the
/// file is marked as a run that has not quit before anything of it is
/// restored. A window's first save comes a moment after it opens, and a page
/// that takes the browser down sooner than that would otherwise leave the
/// file saying the run before had quit, and be loaded again every launch.
/// Only for the copy that stays: one that hands over to a copy already
/// running must leave the file alone.
pub fn load_to_run() -> Session {
    match path() {
        Some(path) => load_to_run_at(&path),
        None => Session::default(),
    }
}

fn load_to_run_at(path: &std::path::Path) -> Session {
    let mut file = crate::prefs::load_object(path).into_map();
    let session = from_json(&Value::Object(file.clone()));
    if session.clean_exit {
        // The file as it is, fields of a newer version included, with only
        // the mark changed. Under the lock the saves take, though none can
        // be on its way this early.
        let _written = WRITTEN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.insert("clean_exit".into(), Value::Bool(false));
        let bytes = Value::Object(file).to_string();
        if let Err(error) = crate::prefs::write_atomic(path, bytes.as_bytes()) {
            log::warn!("could not mark the session as running: {error}");
        }
    }
    session
}

/// Sets the session file aside, for when restoring it is what went wrong.
/// Says where it went: it is renamed, not deleted.
pub fn set_aside() -> Option<PathBuf> {
    crate::prefs::set_aside(&path()?)
}

/// The newest generation written so far.
static WRITTEN: Mutex<u64> = Mutex::new(0);

/// Saves a session, unless a later `generation` got there first. Background
/// saves can finish out of order, and the last one has to win.
pub fn write(generation: u64, session: &Session) {
    let Some(path) = path() else {
        return;
    };
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if generation >= *written {
        *written = generation;
        let bytes = to_json(session).to_string();
        if let Err(error) = crate::prefs::write_atomic(&path, bytes.as_bytes()) {
            log::warn!("could not save the session: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(url: &str) -> SavedTab {
        SavedTab {
            url: url.into(),
            title: format!("Title of {url}"),
            name: None,
            last_used: 1_700_000_000,
            profile: None,
        }
    }

    #[test]
    fn a_tab_keeps_its_profile_main_included() {
        for profile in [None, Some(None), Some(Some("Work".to_string()))] {
            let saved = SavedTab {
                profile,
                ..tab("https://a/")
            };
            assert_eq!(tab_from_json(&tab_to_json(&saved)), Some(saved));
        }
    }

    #[test]
    fn a_tab_keeps_the_name_it_was_given() {
        let saved = SavedTab {
            name: Some("Mail".into()),
            ..tab("https://a/")
        };
        assert_eq!(tab_from_json(&tab_to_json(&saved)), Some(saved));
    }

    fn session() -> Session {
        Session {
            clean_exit: false,
            windows: vec![
                SavedWindow {
                    placement: Some(Placement {
                        bounds: Rect {
                            x: -1440.,
                            y: 25.5,
                            width: 1280.,
                            height: 860.,
                        },
                        mode: WindowMode::Fullscreen,
                        display: Some(69_734_208),
                    }),
                    current_space: Some(1_730_000_000_000),
                    active: Some(TabRef::Today(1)),
                    spaces: vec![
                        SpaceTabs {
                            space: 1_730_000_000_000,
                            today: vec![tab("https://a.test/"), tab("https://b.test/?q=å")],
                            last_active: Some(TabRef::Pin("https://pin.test/".into())),
                            splits: vec![SavedSplit {
                                left: TabRef::Today(1),
                                right: TabRef::Pin("https://pin.test/".into()),
                                share: 0.25,
                                row_is_right: true,
                            }],
                        },
                        SpaceTabs {
                            space: 2,
                            today: Vec::new(),
                            last_active: Some(TabRef::Favorite("https://fav.test/".into())),
                            splits: Vec::new(),
                        },
                    ],
                    closed: vec![ClosedTab {
                        url: "https://closed.test/".into(),
                        title: "Closed".into(),
                    }],
                },
                SavedWindow {
                    placement: None,
                    current_space: None,
                    active: None,
                    spaces: Vec::new(),
                    closed: Vec::new(),
                },
            ],
            little: vec![
                SavedLittle {
                    tab: tab("https://out.test/"),
                    placement: Some(Placement {
                        bounds: Rect {
                            x: 40.,
                            y: 60.,
                            width: 900.,
                            height: 700.,
                        },
                        mode: WindowMode::Windowed,
                        display: Some(1),
                    }),
                },
                SavedLittle {
                    tab: tab("https://nowhere.test/"),
                    placement: None,
                },
            ],
        }
    }

    #[test]
    fn a_session_survives_the_round_trip() {
        let session = session();
        let text = to_json(&session).to_string();
        let read = from_json(&serde_json::from_str(&text).unwrap());
        assert_eq!(read, session);
    }

    #[test]
    fn a_launch_marks_the_session_as_not_having_quit_and_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("orbit-session-run-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        let saved = json!({
            "version": 99,
            "clean_exit": true,
            "from_the_future": [1, 2],
            "windows": [{"spaces": [{"space": 3, "today": [{"url": "https://a.test/"}]}]}],
        });
        std::fs::write(&path, saved.to_string()).unwrap();
        // This launch is told the last run quit, and the next one that this
        // one did not, unless it saves on its way out.
        let first = load_to_run_at(&path);
        assert!(first.clean_exit);
        assert_eq!(first.windows.len(), 1);
        let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(kept["clean_exit"], json!(false));
        assert_eq!(kept["from_the_future"], json!([1, 2]));
        assert_eq!(kept["windows"], saved["windows"]);
        let second = load_to_run_at(&path);
        assert!(!second.clean_exit);
        assert_eq!(second.windows, first.windows);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn nothing_saved_means_a_clean_first_launch() {
        assert_eq!(from_json(&json!({})), Session::default());
    }

    #[test]
    fn a_file_from_a_future_version_gives_what_it_can() {
        let read = from_json(&json!({
            "version": 99,
            "clean_exit": false,
            "profiles": {"new": "thing"},
            "windows": [{
                "tiling": "left",
                "active": {"split": [1, 2]},
                "spaces": [{
                    "space": 3,
                    "group": "unknown",
                    "today": [{"url": "https://a.test/", "pinned_by": "x"}],
                }],
            }],
        }));
        assert!(!read.clean_exit);
        assert_eq!(read.windows.len(), 1);
        let window = &read.windows[0];
        assert_eq!(window.active, None);
        assert_eq!(window.spaces[0].today[0].url, "https://a.test/");
    }

    #[test]
    fn a_damaged_file_loses_only_the_damaged_parts() {
        let read = from_json(&json!({
            "windows": [
                7,
                {
                    "placement": {"x": "left", "y": 0, "width": 800, "height": 600},
                    "current_space": "work",
                    "active": {"today": "first"},
                    "closed": [{"title": "no url"}, {"url": "https://kept.test/"}],
                    "spaces": [
                        "not a space",
                        {"today": [{"url": "https://no-space.test/"}]},
                        {
                            "space": 1,
                            "today": [{"url": ""}, {}, 3, {"url": "https://ok.test/"}],
                            "last_active": 12,
                        },
                    ],
                },
            ],
            "little": [3, {"placement": {}}, {"tab": {"url": "https://out.test/"}}],
        }));
        assert_eq!(read.little.len(), 1);
        assert_eq!(read.little[0].tab.url, "https://out.test/");
        assert_eq!(read.windows.len(), 1);
        let window = &read.windows[0];
        assert_eq!(window.placement, None);
        assert_eq!(window.current_space, None);
        assert_eq!(window.active, None);
        assert_eq!(window.closed.len(), 1);
        assert_eq!(window.spaces.len(), 1);
        assert_eq!(window.spaces[0].today.len(), 1);
        assert_eq!(window.spaces[0].today[0].url, "https://ok.test/");
        assert_eq!(window.spaces[0].last_active, None);
    }

    #[test]
    fn files_of_the_wrong_shape_are_empty_sessions() {
        for value in [json!(null), json!([1, 2]), json!({"windows": "many"})] {
            assert!(from_json(&value).windows.is_empty());
        }
    }

    #[test]
    fn impossible_window_sizes_are_dropped() {
        let value = json!({"x": 0, "y": 0, "width": 0, "height": 600});
        assert_eq!(placement_from_json(&value), None);
    }

    #[test]
    fn the_closed_list_keeps_the_most_recent() {
        let mut window = session().windows.remove(0);
        window.closed = (0..150)
            .map(|index| ClosedTab {
                url: format!("https://{index}.test/"),
                title: String::new(),
            })
            .collect();
        let read = window_from_json(&window_to_json(&window)).unwrap();
        assert_eq!(read.closed.len(), CLOSED_KEPT);
        assert_eq!(read.closed.last().unwrap().url, "https://149.test/");
    }

    #[test]
    fn a_window_with_nothing_in_it_is_not_worth_restoring() {
        let mut window = session().windows.remove(0);
        assert!(window.has_tabs());
        window.active = None;
        window
            .spaces
            .iter_mut()
            .for_each(|space| space.today.clear());
        assert!(!window.has_tabs());
    }

    const SCREEN: Rect = Rect {
        x: 0.,
        y: 0.,
        width: 1440.,
        height: 900.,
    };

    fn at(x: f32, y: f32) -> Rect {
        Rect {
            x,
            y,
            width: 800.,
            height: 600.,
        }
    }

    #[test]
    fn a_window_on_a_display_that_is_there_stays_put() {
        assert!(reachable(&at(100., 100.), &SCREEN));
        // Mostly off the side, but still something to grab.
        assert!(reachable(&at(1200., 100.), &SCREEN));
    }

    #[test]
    fn a_window_past_the_edge_of_a_smaller_display_is_not_reachable() {
        assert!(!reachable(&at(2000., 100.), &SCREEN));
        assert!(!reachable(&at(100., -700.), &SCREEN));
        assert!(!reachable(&at(100., 880.), &SCREEN));
    }

    #[test]
    fn a_window_that_fits_is_left_where_it_is() {
        assert_eq!(fit(&at(100., 100.), &SCREEN), at(100., 100.));
    }

    #[test]
    fn a_window_too_big_for_the_screen_shrinks_to_it() {
        let big = Rect {
            x: 0.,
            y: 0.,
            width: 2000.,
            height: 1200.,
        };
        assert_eq!(fit(&big, &SCREEN), SCREEN);
    }

    #[test]
    fn a_window_hanging_off_an_edge_is_moved_back_on() {
        // Past the bottom right: moved up and left, its size kept.
        assert_eq!(fit(&at(1000., 500.), &SCREEN), at(640., 300.));
        // Above and left of a screen that starts below a menu bar.
        let below_menu = Rect {
            y: 25.,
            height: 875.,
            ..SCREEN
        };
        assert_eq!(fit(&at(-50., 0.), &below_menu), at(0., 25.));
    }

    #[test]
    fn unix_time_moves_forward_from_the_present() {
        assert!(unix_now() > 1_700_000_000);
    }
}
