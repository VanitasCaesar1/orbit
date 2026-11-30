//! Small UI preferences that survive a restart, kept as JSON next to the
//! browser profile, and how every JSON file in the profile gets saved.
//!
//! A save never touches the file in place: a crash leaves either the old file
//! or the new one. The copy before the last save stays beside it as `.bak`. A
//! file that cannot be read is moved aside, never written over, so whatever
//! is left in it can still be dug out by hand.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value};

/// Saves run from several threads and share a temp file name per file.
static SAVES: Mutex<()> = Mutex::new(());

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Puts `bytes` at `path` in one step: it is on disk under a temp name before
/// it takes the real one.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent();
    if let Some(dir) = dir {
        fs::create_dir_all(dir)?;
    }
    let temp = sibling(path, ".tmp");
    let written = fs::File::create(&temp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(error) = written.and_then(|()| fs::rename(&temp, path)) {
        fs::remove_file(&temp).ok();
        return Err(error);
    }
    // The rename is only safe once the folder has reached the disk too. Not
    // every filesystem can sync a folder, and the file is in place regardless.
    if let Some(dir) = dir.and_then(|dir| fs::File::open(dir).ok()) {
        dir.sync_all().ok();
    }
    Ok(())
}

/// Moves a damaged file out of the way, under a name no later save uses.
fn move_aside(path: &Path) -> io::Result<PathBuf> {
    let aside = rename_aside(path, "corrupt")?;
    log::warn!(
        "{} is damaged; moved to {}",
        path.display(),
        aside.display()
    );
    Ok(aside)
}

/// Renames `path` to `<path>.<label>-<time>`, under a name nothing else has.
fn rename_aside(path: &Path, label: &str) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut aside = sibling(path, &format!(".{label}-{now}"));
    let mut attempt = 1;
    while aside.exists() {
        aside = sibling(path, &format!(".{label}-{now}-{attempt}"));
        attempt += 1;
    }
    fs::rename(path, &aside)?;
    Ok(aside)
}

/// Keeps what is at `path` as its `.bak`. A link rather than a copy: the file
/// is never written in place, so the two cannot drift, and it spares a second
/// sync on every save.
fn keep_last_good(path: &Path) -> io::Result<()> {
    let backup = sibling(path, ".bak");
    match fs::remove_file(&backup) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::hard_link(path, &backup).or_else(|_| fs::copy(path, &backup).map(|_| ()))
}

fn is_json(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok()
}

/// Saves `bytes` at `path`, all or nothing, and keeps what was there as the
/// file's `.bak`. A JSON file that no longer parses is not the last good copy,
/// and it does not get written over either: it is moved aside first.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let _one_at_a_time = SAVES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match fs::read(path) {
        Ok(old) if is_json(bytes) && !is_json(&old) => {
            move_aside(path)?;
        }
        Ok(_) => {
            // The save matters more than its backup.
            if let Err(error) = keep_last_good(path) {
                log::warn!("could not keep a copy of {}: {error}", path.display());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            move_aside(path)?;
        }
    }
    replace_file(path, bytes)
}

/// What came back from reading a JSON file in the profile.
#[derive(Debug, PartialEq)]
pub enum Loaded {
    /// It has never been saved.
    Missing,
    Good(Map<String, Value>),
    /// The file was lost or damaged, and this is its `.bak`, now back in
    /// place. A damaged file has been moved aside.
    Restored(Map<String, Value>),
    /// The file was damaged and has been moved aside, with no good `.bak`.
    Damaged,
}

impl Loaded {
    /// The contents, or nothing. Safe to modify and save: a damaged file is
    /// out of the way by now.
    pub fn into_map(self) -> Map<String, Value> {
        match self {
            Self::Good(map) | Self::Restored(map) => map,
            Self::Missing | Self::Damaged => Map::new(),
        }
    }
}

fn parse_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Reads a JSON file that holds an object.
pub fn load_object(path: &Path) -> Loaded {
    let _one_at_a_time = SAVES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let damaged = match fs::read(path) {
        Ok(bytes) => match parse_object(&bytes) {
            Some(map) => return Loaded::Good(map),
            None => true,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            log::warn!("could not read {}: {error}", path.display());
            true
        }
    };
    let aside = damaged.then(|| move_aside(path));
    if let Some(Err(error)) = &aside {
        log::error!("could not move {} aside: {error}", path.display());
    }
    let backup = fs::read(sibling(path, ".bak")).ok();
    let Some((bytes, map)) = backup.and_then(|bytes| parse_object(&bytes).map(|map| (bytes, map)))
    else {
        return if damaged {
            Loaded::Damaged
        } else {
            Loaded::Missing
        };
    };
    log::warn!("restoring {} from its last good copy", path.display());
    // With the damaged file still there, leave it for a later attempt.
    if !matches!(aside, Some(Err(_))) {
        if let Err(error) = replace_file(path, &bytes) {
            log::warn!("could not put {} back: {error}", path.display());
        }
    }
    Loaded::Restored(map)
}

/// Sets a file that cannot be trusted aside, and its `.bak` too, which would
/// otherwise come straight back in its place. Both are renamed, not deleted,
/// so what was in them can still be got back. Says where the file went.
pub fn set_aside(path: &Path) -> Option<PathBuf> {
    let _one_at_a_time = SAVES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let moved: Vec<_> = [path.to_path_buf(), sibling(path, ".bak")]
        .into_iter()
        .filter(|path| path.exists())
        .filter_map(|path| match rename_aside(&path, "set-aside") {
            Ok(aside) => {
                log::warn!("set {} aside, as {}", path.display(), aside.display());
                Some(aside)
            }
            Err(error) => {
                log::error!("could not move {} aside: {error}", path.display());
                None
            }
        })
        .collect();
    moved.into_iter().next()
}

/// Saves a JSON object, saying so in the log if it cannot.
pub fn save_object(path: &Path, map: Map<String, Value>, what: &str) {
    if let Err(error) = write_atomic(path, Value::Object(map).to_string().as_bytes()) {
        log::warn!("could not save {what}: {error}");
    }
}

/// The schema version of a profile file's contents. A file from before files
/// had versions is version 1.
pub fn version_of(map: &Map<String, Value>) -> u64 {
    map.get("version").and_then(Value::as_u64).unwrap_or(1)
}

/// Saves `map` at `path`, all or nothing, as a file of schema `version`, the
/// one this build writes. Callers merge into what the file already holds
/// rather than rebuild it, so keys this build does not know are written back
/// as they were.
///
/// A file a newer build wrote may hold what no merge can keep, such as a field
/// this build reads under its old name. So before the first save over one, the
/// whole file is copied aside as `<name>.v<its version>` and the save goes
/// ahead: refusing every save would lose each change made in this build
/// instead. The file then says this build's version, which is true of what is
/// in it. If the copy cannot be made, nothing is written.
pub fn write_versioned(path: &Path, mut map: Map<String, Value>, version: u64) -> io::Result<()> {
    keep_newer_aside(path, version)?;
    map.insert("version".into(), Value::from(version));
    write_atomic(path, Value::Object(map).to_string().as_bytes())
}

/// Copies the file at `path` aside if a build newer than one that knows
/// `known` wrote it. See [`write_versioned`].
fn keep_newer_aside(path: &Path, known: u64) -> io::Result<()> {
    let Some(on_disk) = fs::read(path).ok().and_then(|bytes| parse_object(&bytes)) else {
        return Ok(());
    };
    let found = version_of(&on_disk);
    if found <= known {
        return Ok(());
    }
    let aside = sibling(path, &format!(".v{found}"));
    fs::copy(path, &aside)?;
    log::warn!(
        "{} is from a newer version ({found}; this build knows {known}); \
         a copy is kept at {} before it is saved over",
        path.display(),
        aside.display()
    );
    Ok(())
}

/// The browser's folder in Application Support, which is also Chromium's
/// profile. See [`crate::brand::profile_dir`].
pub fn profile_dir() -> Option<PathBuf> {
    crate::brand::profile_dir()
}

/// The schema version of `ui-preferences.json` this build writes. See
/// [`write_versioned`] for a file from a newer one.
const VERSION: u64 = 1;

fn path() -> Option<PathBuf> {
    Some(profile_dir()?.join("ui-preferences.json"))
}

/// Makes Chromium's `Default` the main profile again. Chromium starts on the
/// profile it last showed a window of its own for, and once its installer has
/// opened one for a space's profile, that profile becomes Orbit's main one:
/// every space on Main then signs in with that space's accounts and runs its
/// extensions. Orbit never wants anything but `Default` there. Run before CEF
/// starts, which reads `Local State` once.
pub fn keep_main_profile_default() {
    let Some(path) = profile_dir().map(|dir| dir.join("Local State")) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut state) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if !point_at_default(&mut state) {
        return;
    }
    log::warn!("Chromium had another profile as the main one; it is Default again");
    if let Err(error) = write_atomic(&path, state.to_string().as_bytes()) {
        log::error!("could not make Default the main profile: {error}");
    }
}

/// [`keep_main_profile_default`] on `Local State`'s contents. Says whether
/// anything changed.
fn point_at_default(state: &mut serde_json::Value) -> bool {
    let Some(profile) = state.get_mut("profile").and_then(|p| p.as_object_mut()) else {
        return false;
    };
    let mut changed = false;
    let last = profile.get("last_used").and_then(|last| last.as_str());
    if last.is_some_and(|last| last != "Default") {
        profile.insert("last_used".into(), "Default".into());
        changed = true;
    }
    let active = profile
        .get("last_active_profiles")
        .and_then(|a| a.as_array());
    if active.is_some_and(|active| !active.is_empty()) {
        profile.insert("last_active_profiles".into(), serde_json::json!([]));
        changed = true;
    }
    changed
}

fn read() -> Map<String, Value> {
    path().map_or_else(Map::new, |path| load_object(&path).into_map())
}

/// Each change to `ui-preferences.json` reads the file, changes it and writes
/// it back. The spaces are written from a background thread, so changes take
/// turns, or one would write over what another had just changed.
static EDITS: Mutex<()> = Mutex::new(());

fn edit(what: &str, change: impl FnOnce(&mut Map<String, Value>)) {
    let _one_at_a_time = EDITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut prefs = read();
    change(&mut prefs);
    save(prefs, what);
}

fn save(prefs: Map<String, Value>, what: &str) {
    let Some(path) = path() else {
        return;
    };
    if let Err(error) = write_versioned(&path, prefs, VERSION) {
        log::warn!("could not save {what}: {error}");
    }
}

pub fn sidebar_width() -> Option<f32> {
    read()
        .get("sidebar_width")?
        .as_f64()
        .map(|width| width as f32)
}

pub fn set_sidebar_width(width: f32) {
    edit("the sidebar width", |prefs| {
        prefs.insert("sidebar_width".into(), Value::from(width.round() as f64));
    });
}

/// Whether an agent's window shows its console, the log of the agent's
/// calls. As the person last left it, in any agent's window: shown until
/// they put it away, and away until they bring it back.
pub fn agent_console() -> bool {
    read()
        .get("agent_console")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn set_agent_console(shown: bool) {
    edit("whether the agent console shows", |prefs| {
        prefs.insert("agent_console".into(), Value::from(shown));
    });
}

/// Where agents' windows open: where the person last left one, in any
/// agent's window, as with the console.
pub fn agent_window() -> Option<crate::session::Placement> {
    read()
        .get("agent_window")
        .and_then(crate::session::placement_from_json)
}

pub fn set_agent_window(placement: &crate::session::Placement) {
    edit("where agents' windows open", |prefs| {
        let place = crate::session::placement_to_json(placement);
        prefs.insert("agent_window".into(), place);
    });
}

/// Whether links from other apps open in a little window rather than a tab.
pub fn little_links() -> bool {
    read()
        .get("little_links")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn set_little_links(little: bool) {
    edit("where links open", |prefs| {
        prefs.insert("little_links".into(), Value::Bool(little));
    });
}

/// A pinned tab, as kept between launches.
#[derive(Clone)]
pub struct SavedPin {
    pub url: String,
    pub title: String,
    /// What it was renamed to, if it was.
    pub name: Option<String>,
    pub favicon: Option<Arc<gpui::RenderImage>>,
    /// The folder it is in, by the id in this file.
    pub folder: Option<u64>,
    /// The profile of a favorite, which has no space to take one from.
    pub profile: Option<String>,
}

/// A folder of pinned tabs, as kept between launches.
#[derive(Clone)]
pub struct SavedFolder {
    pub id: u64,
    pub parent: Option<u64>,
    pub name: String,
    pub collapsed: bool,
}

/// Where a pinned site's icon is kept: one PNG per URL.
fn favicon_path(url: &str) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    Some(
        profile_dir()?
            .join("pin-icons")
            .join(format!("{:016x}.png", hasher.finish())),
    )
}

/// A space, as kept between launches: its look and its pinned tabs. Today's
/// tabs belong to a window, and are kept with its session.
#[derive(Clone)]
pub struct SavedSpace {
    /// The same in every window and across launches.
    pub id: u64,
    pub name: String,
    pub icon: String,
    pub theme: crate::style::SpaceTheme,
    pub pins: Vec<SavedPin>,
    /// Its favorites, the grid of icons above it.
    pub favorites: Vec<SavedPin>,
    pub folders: Vec<SavedFolder>,
    /// Whether the pinned section is folded away.
    pub pins_collapsed: bool,
    /// The profile its tabs sign in with. `None` is the main one.
    pub profile: Option<String>,
}

pub fn read_pins(pins: Option<&Value>) -> Vec<SavedPin> {
    read_pins_with(pins, Icons::Load)
}

/// Whether reading the spaces reads their pins' icons too, which is a file
/// and a PNG to decode for each pin.
#[derive(Clone, Copy, PartialEq)]
enum Icons {
    Load,
    Skip,
}

fn read_pins_with(pins: Option<&Value>, icons: Icons) -> Vec<SavedPin> {
    let Some(Value::Array(pins)) = pins else {
        return Vec::new();
    };
    pins.iter()
        .filter_map(|pin| {
            let saved = pin.get("url")?.as_str()?;
            let title = pin
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let favicon = favicon_path(saved)
                .filter(|_| icons == Icons::Load)
                .and_then(|path| load_favicon(&path));
            // A pin of one of the browser's own pages from before its id
            // was fixed, or saved by name.
            let url = crate::extensions::current_address(saved);
            Some(SavedPin {
                name: text(pin, "name"),
                url,
                title,
                favicon,
                folder: pin.get("folder").and_then(Value::as_u64),
                profile: text(pin, "profile"),
            })
        })
        .collect()
}

/// A string in `value`, if it is there and not empty.
fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn read_folders(folders: Option<&Value>) -> Vec<SavedFolder> {
    let Some(Value::Array(folders)) = folders else {
        return Vec::new();
    };
    folders
        .iter()
        .filter_map(|folder| {
            Some(SavedFolder {
                id: folder.get("id")?.as_u64()?,
                parent: folder.get("parent").and_then(Value::as_u64),
                name: text(folder, "name").unwrap_or_else(|| "Folder".into()),
                collapsed: folder
                    .get("collapsed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn folders_json(folders: &[SavedFolder]) -> Vec<Value> {
    folders
        .iter()
        .map(|folder| {
            serde_json::json!({
                "id": folder.id,
                "parent": folder.parent,
                "name": folder.name,
                "collapsed": folder.collapsed,
            })
        })
        .collect()
}

/// A theme as `{"colors": [[hue, saturation], ...], "intensity", "grain"}`.
/// Themes used to be saved as an index into a list; an index picks the
/// preset that took that place.
fn read_theme(value: Option<&Value>) -> crate::style::SpaceTheme {
    use crate::style::{theme_preset, SpaceTheme, ThemeColor, MAX_THEME_COLORS};
    let Some(value) = value else {
        return theme_preset(0);
    };
    if let Some(index) = value.as_u64() {
        return theme_preset(index as usize);
    }
    let colors: Vec<_> = value
        .get("colors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|color| {
            Some(ThemeColor {
                hue: color.get(0)?.as_f64()? as f32,
                saturation: (color.get(1)?.as_f64()? as f32).clamp(0., 1.),
            })
        })
        .take(MAX_THEME_COLORS)
        .collect();
    if colors.is_empty() {
        return theme_preset(0);
    }
    SpaceTheme {
        colors,
        intensity: value
            .get("intensity")
            .and_then(Value::as_f64)
            .map_or(0.6, |intensity| intensity as f32),
        grain: value.get("grain").and_then(Value::as_bool).unwrap_or(true),
    }
}

fn theme_json(theme: &crate::style::SpaceTheme) -> Value {
    let colors: Vec<_> = theme
        .colors
        .iter()
        .map(|color| serde_json::json!([color.hue, color.saturation]))
        .collect();
    serde_json::json!({
        "colors": colors,
        "intensity": theme.intensity,
        "grain": theme.grain,
    })
}

/// A new space's id. Ids from the clock cannot meet the small ones older
/// spaces were given, or any from an earlier run.
pub fn new_space_id() -> u64 {
    static LAST: Mutex<u64> = Mutex::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *last = now.max(*last + 1);
    *last
}

/// An id for each space, from what was stored for it. Spaces saved before
/// they had ids, or whose id is taken, get one from their place in the list,
/// so that reading the same file twice gives the same ids.
fn space_ids(stored: &[Option<u64>]) -> Vec<u64> {
    let mut taken = std::collections::HashSet::new();
    let kept: Vec<_> = stored
        .iter()
        .map(|id| id.filter(|id| *id != 0 && taken.insert(*id)))
        .collect();
    kept.iter()
        .enumerate()
        .map(|(index, id)| {
            id.unwrap_or_else(|| {
                let free = (index as u64 + 1..).find(|id| !taken.contains(id));
                let id = free.unwrap_or_default();
                taken.insert(id);
                id
            })
        })
        .collect()
}

/// Spaces from their saved form.
pub fn read_spaces(spaces: &[Value]) -> Vec<SavedSpace> {
    read_spaces_with(spaces, Icons::Load)
}

fn read_spaces_with(spaces: &[Value], icons: Icons) -> Vec<SavedSpace> {
    let stored: Vec<_> = spaces
        .iter()
        .map(|space| space.get("id").and_then(Value::as_u64))
        .collect();
    spaces
        .iter()
        .zip(space_ids(&stored))
        .map(|(space, id)| SavedSpace {
            id,
            name: space
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Space")
                .to_string(),
            icon: space
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            theme: read_theme(space.get("theme")),
            pins: read_pins_with(space.get("pinned_tabs"), icons),
            favorites: read_pins_with(space.get("favorites"), icons),
            folders: read_folders(space.get("folders")),
            pins_collapsed: space
                .get("pins_collapsed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            profile: text(space, "profile"),
        })
        .collect()
}

/// The saved spaces and favorites, as they are in the file, to take elsewhere.
pub fn portable() -> Value {
    let prefs = read();
    serde_json::json!({
        "spaces": prefs.get("spaces").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
        "favorites": prefs.get("favorites").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
    })
}

/// The saved spaces, and which one was showing. Before spaces existed there
/// was one list of pins: it becomes the first space. A save still waiting to
/// be written counts as saved.
pub fn spaces() -> (Vec<SavedSpace>, usize) {
    if let Some(pending) = lock(&PENDING_SPACES).as_ref() {
        return (pending.spaces.clone(), pending.current);
    }
    parse_spaces(&read())
}

/// Each space's id and look, and which one was showing: what a window needs
/// before it has anything in it, without reading every pin's icon.
pub fn space_looks() -> (Vec<(u64, crate::style::SpaceTheme)>, usize) {
    let looks = |spaces: Vec<SavedSpace>| -> Vec<_> {
        spaces
            .into_iter()
            .map(|space| (space.id, space.theme))
            .collect()
    };
    if let Some(pending) = lock(&PENDING_SPACES).as_ref() {
        return (looks(pending.spaces.clone()), pending.current);
    }
    let (spaces, current) = parse_spaces_only(&read(), Icons::Skip);
    (looks(spaces), current)
}

fn parse_spaces(prefs: &Map<String, Value>) -> (Vec<SavedSpace>, usize) {
    let (mut spaces, current) = parse_spaces_only(prefs, Icons::Load);
    adopt_shared_favorites(&mut spaces, read_pins(prefs.get("favorites")), current);
    (spaces, current)
}

/// Favorites were once one list for every space. Each goes to the first space
/// in its profile, or else the one showing, and keeps that profile.
pub fn adopt_shared_favorites(spaces: &mut [SavedSpace], favorites: Vec<SavedPin>, current: usize) {
    if spaces.is_empty() {
        return;
    }
    for pin in favorites {
        let profile = pin.profile.as_deref().unwrap_or_default();
        let home = spaces
            .iter()
            .position(|space| space.profile.as_deref().unwrap_or_default() == profile)
            .unwrap_or(current.min(spaces.len() - 1));
        let space = &mut spaces[home];
        if !space.favorites.iter().any(|other| other.url == pin.url) {
            space.favorites.push(pin);
        }
    }
}

fn parse_spaces_only(prefs: &Map<String, Value>, icons: Icons) -> (Vec<SavedSpace>, usize) {
    let Some(Value::Array(spaces)) = prefs.get("spaces") else {
        let pins = read_pins_with(prefs.get("pinned_tabs"), icons);
        return (
            vec![SavedSpace {
                id: 1,
                name: "Personal".into(),
                icon: String::new(),
                theme: crate::style::theme_preset(0),
                pins,
                favorites: Vec::new(),
                folders: Vec::new(),
                pins_collapsed: false,
                profile: None,
            }],
            0,
        );
    };
    let spaces = read_spaces_with(spaces, icons);
    let current = prefs
        .get("current_space")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    (spaces, current)
}

fn pins_json(pins: &[SavedPin]) -> Vec<Value> {
    pins.iter()
        .map(|pin| {
            serde_json::json!({
                "url": pin.url,
                "title": pin.title,
                "name": pin.name,
                "folder": pin.folder,
                "profile": pin.profile,
            })
        })
        .collect()
}

/// Spaces waiting to be written, and the save they are.
struct PendingSpaces {
    generation: u64,
    spaces: Vec<SavedSpace>,
    current: usize,
}

/// The latest save of the spaces not yet written, if any: saves in a burst
/// share one write.
static PENDING_SPACES: Mutex<Option<PendingSpaces>> = Mutex::new(None);
/// Numbers the saves of the spaces, for them to reach the disk in order.
static SPACES_SAVES: AtomicU64 = AtomicU64::new(0);
/// The newest save of the spaces written so far.
static SPACES_WRITTEN: Mutex<u64> = Mutex::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_spaces_save() -> u64 {
    SPACES_SAVES.fetch_add(1, Ordering::SeqCst) + 1
}

/// Saves the spaces now. Says if it could not, so an import can undo itself.
pub fn set_spaces(spaces: &[SavedSpace], current: usize) -> Result<(), String> {
    let generation = next_spaces_save();
    // A save still waiting is older than this one, which has all of it.
    let mut pending = lock(&PENDING_SPACES);
    if pending
        .as_ref()
        .is_some_and(|pending| pending.generation < generation)
    {
        *pending = None;
    }
    drop(pending);
    write_spaces(generation, spaces, current)
}

/// Saves the spaces in a moment, off the main thread: pages ask for a save
/// whenever a pin's title or icon changes, Gmail's and Slack's all day, and a
/// write waits for the disk. Says whether nothing was waiting yet, and so the
/// caller has to get [`flush_spaces`] run; a save already waiting takes this
/// one's place.
pub fn queue_spaces(spaces: Vec<SavedSpace>, current: usize) -> bool {
    let generation = next_spaces_save();
    let mut pending = lock(&PENDING_SPACES);
    let first = pending.is_none();
    *pending = Some(PendingSpaces {
        generation,
        spaces,
        current,
    });
    first
}

/// Held from taking the waiting save until it is written.
static FLUSHING_SPACES: Mutex<()> = Mutex::new(());

/// Writes the spaces [`queue_spaces`] left waiting, if any. From a background
/// thread, or on the way out: and on the way out it does not come back until
/// a write the background thread has already taken is on the disk, or the
/// app could be gone before it.
pub fn flush_spaces() {
    let _until_written = lock(&FLUSHING_SPACES);
    let Some(pending) = lock(&PENDING_SPACES).take() else {
        return;
    };
    if let Err(error) = write_spaces(pending.generation, &pending.spaces, pending.current) {
        log::warn!("could not save spaces: {error}");
    }
}

/// Writes save `generation` of the spaces, unless a later one got there
/// first: saves can finish out of order, and the last one has to win.
fn write_spaces(generation: u64, spaces: &[SavedSpace], current: usize) -> Result<(), String> {
    let path = path().ok_or("no home folder")?;
    write_spaces_at(&path, generation, spaces, current)
}

fn write_spaces_at(
    path: &Path,
    generation: u64,
    spaces: &[SavedSpace],
    current: usize,
) -> Result<(), String> {
    let mut written = lock(&SPACES_WRITTEN);
    if generation < *written {
        return Ok(());
    }
    *written = generation;
    let pins = spaces
        .iter()
        .flat_map(|space| space.pins.iter().chain(&space.favorites));
    for pin in pins {
        save_pin_icon(pin);
    }
    let _one_at_a_time = lock(&EDITS);
    let mut prefs = load_object(path).into_map();
    let before = prefs.clone();
    put_spaces(&mut prefs, spaces, current);
    // Most saves change nothing in the file: an icon, or nothing at all.
    if prefs == before {
        return Ok(());
    }
    write_versioned(path, prefs, VERSION).map_err(|error| error.to_string())
}

/// The icon each pin's file holds, by the file, as the image it came from or
/// was read into. An icon only goes to disk when it is not the one there:
/// every save has every pin in it, and encoding each pin's PNG, and reading
/// each file to compare, on every save is what held the browser up.
static SAVED_ICONS: Mutex<Option<HashMap<PathBuf, Weak<gpui::RenderImage>>>> = Mutex::new(None);

/// Whether `icon` is what `path` was last known to hold.
fn icon_is_saved(path: &Path, icon: &Arc<gpui::RenderImage>) -> bool {
    let known = lock(&SAVED_ICONS);
    let saved = known.as_ref().and_then(|known| known.get(path));
    saved.is_some_and(|saved| Weak::ptr_eq(saved, &Arc::downgrade(icon)))
}

fn note_icon_saved(path: PathBuf, icon: &Arc<gpui::RenderImage>) {
    lock(&SAVED_ICONS)
        .get_or_insert_with(HashMap::new)
        .insert(path, Arc::downgrade(icon));
}

/// Writes a pin's icon if it is new since it was last written or read.
fn save_pin_icon(pin: &SavedPin) {
    let (Some(icon), Some(path)) = (&pin.favicon, favicon_path(&pin.url)) else {
        return;
    };
    if icon_is_saved(&path, icon) {
        return;
    }
    match save_favicon(icon, &path) {
        Ok(()) => note_icon_saved(path, icon),
        Err(error) => {
            log::warn!("could not save a pinned site's icon: {error}");
            log::debug!("the icon not saved was for {}", pin.url);
        }
    }
}

/// Puts the spaces in the file's contents. Each space is merged into what the
/// file had for it, found by id as [`read_spaces`] gives them, so what a newer
/// build keeps in a space survives this one saving it.
fn put_spaces(prefs: &mut Map<String, Value>, spaces: &[SavedSpace], current: usize) {
    let stored: &[Value] = match prefs.get("spaces") {
        Some(Value::Array(stored)) => stored,
        _ => &[],
    };
    let ids: Vec<_> = stored
        .iter()
        .map(|space| space.get("id").and_then(Value::as_u64))
        .collect();
    let mut before: std::collections::HashMap<u64, Map<String, Value>> = space_ids(&ids)
        .into_iter()
        .zip(stored)
        .filter_map(|(id, space)| Some((id, space.as_object()?.clone())))
        .collect();
    let list = spaces
        .iter()
        .map(|space| {
            let mut object = before.remove(&space.id).unwrap_or_default();
            let known = serde_json::json!({
                "id": space.id,
                "name": space.name,
                "icon": space.icon,
                "theme": theme_json(&space.theme),
                "pinned_tabs": pins_json(&space.pins),
                "favorites": pins_json(&space.favorites),
                "folders": folders_json(&space.folders),
                "pins_collapsed": space.pins_collapsed,
                "profile": space.profile,
            });
            if let Value::Object(known) = known {
                object.extend(known);
            }
            Value::Object(object)
        })
        .collect();
    prefs.insert("spaces".into(), Value::Array(list));
    // The favorites live in their spaces now.
    prefs.remove("favorites");
    prefs.insert("current_space".into(), Value::from(current as u64));
    // The pins live in their spaces now.
    prefs.remove("pinned_tabs");
}

/// gpui images are BGRA; PNGs are RGBA.
fn save_favicon(favicon: &gpui::RenderImage, path: &std::path::Path) -> Result<(), String> {
    let size = favicon.size(0);
    let mut pixels = favicon.as_bytes(0).ok_or("no image data")?.to_vec();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = image::RgbaImage::from_raw(size.width.0 as u32, size.height.0 as u32, pixels)
        .ok_or("image data does not match its size")?;
    let mut png = io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    let png = png.into_inner();
    // A page that loads again hands over its icon again, the same. An icon
    // can be fetched again, so it needs no backup, only not to be half
    // written.
    if fs::read(path).is_ok_and(|old| old == png) {
        return Ok(());
    }
    let _one_at_a_time = SAVES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    replace_file(path, &png).map_err(|error| error.to_string())
}

fn load_favicon(path: &std::path::Path) -> Option<Arc<gpui::RenderImage>> {
    let mut image = image::open(path).ok()?.to_rgba8();
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let icon = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(image)]));
    note_icon_saved(path.to_path_buf(), &icon);
    Some(icon)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// An empty folder of its own, gone when the test ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("orbit-prefs-{}-{name}", std::process::id()));
            fs::remove_dir_all(&dir).ok();
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("state.json")
        }

        /// The names of what is in the folder, sorted.
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn aside(&self) -> Vec<String> {
            let names = self.names();
            names
                .into_iter()
                .filter(|name| name.contains(".corrupt-"))
                .collect()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_save_replaces_the_file_and_leaves_no_temp_file() {
        let folder = Folder::new("replace");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":2}").unwrap();
        assert_eq!(fs::read(folder.file()).unwrap(), b"{\"a\":2}");
        assert_eq!(folder.names(), ["state.json", "state.json.bak"]);
    }

    #[test]
    fn a_save_creates_the_folder_it_needs() {
        let folder = Folder::new("create");
        let path = folder.0.join("deeper/still/state.json");
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"{}");
    }

    #[test]
    fn the_last_good_copy_is_kept() {
        let folder = Folder::new("backup");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":2}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":3}").unwrap();
        let backup = sibling(&folder.file(), ".bak");
        assert_eq!(fs::read(backup).unwrap(), b"{\"a\":2}");
    }

    #[test]
    fn the_backup_does_not_follow_the_file_it_was_linked_from() {
        let folder = Folder::new("link");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":2}").unwrap();
        let backup = fs::read(sibling(&folder.file(), ".bak")).unwrap();
        assert_ne!(backup, fs::read(folder.file()).unwrap());
    }

    #[test]
    fn a_file_that_was_never_saved_is_missing() {
        let folder = Folder::new("missing");
        assert_eq!(load_object(&folder.file()), Loaded::Missing);
        assert!(folder.names().is_empty());
    }

    #[test]
    fn a_good_file_reads_back() {
        let folder = Folder::new("good");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        assert_eq!(
            load_object(&folder.file()),
            Loaded::Good(object(json!({"a": 1})))
        );
    }

    #[test]
    fn a_half_written_file_is_moved_aside_and_the_backup_used() {
        let folder = Folder::new("restore");
        write_atomic(&folder.file(), b"{\"spaces\":[1]}").unwrap();
        write_atomic(&folder.file(), b"{\"spaces\":[1,2]}").unwrap();
        fs::write(folder.file(), b"{\"spaces\":[1,2").unwrap();

        assert_eq!(
            load_object(&folder.file()),
            Loaded::Restored(object(json!({"spaces": [1]})))
        );
        let aside = folder.aside();
        assert_eq!(aside.len(), 1);
        assert_eq!(
            fs::read(folder.0.join(&aside[0])).unwrap(),
            b"{\"spaces\":[1,2"
        );
        // The good copy is back, so the next launch has it too.
        assert_eq!(
            load_object(&folder.file()),
            Loaded::Good(object(json!({"spaces": [1]})))
        );
    }

    #[test]
    fn valid_json_that_is_not_an_object_counts_as_damage() {
        let folder = Folder::new("not-object");
        fs::write(folder.file(), b"[1, 2]").unwrap();
        assert_eq!(load_object(&folder.file()), Loaded::Damaged);
        assert_eq!(folder.aside().len(), 1);
    }

    #[test]
    fn a_damaged_file_with_no_backup_is_still_not_overwritten() {
        let folder = Folder::new("no-backup");
        fs::write(folder.file(), b"{\"spaces\":").unwrap();

        let mut prefs = load_object(&folder.file()).into_map();
        assert!(prefs.is_empty());
        prefs.insert("sidebar_width".into(), Value::from(240));
        save_object(&folder.file(), prefs, "the test");

        let aside = folder.aside();
        assert_eq!(aside.len(), 1);
        assert_eq!(fs::read(folder.0.join(&aside[0])).unwrap(), b"{\"spaces\":");
    }

    #[test]
    fn a_save_never_writes_over_a_file_that_was_damaged_behind_its_back() {
        let folder = Folder::new("direct");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":2}").unwrap();
        fs::write(folder.file(), b"garbage").unwrap();

        write_atomic(&folder.file(), b"{\"a\":3}").unwrap();

        let aside = folder.aside();
        assert_eq!(aside.len(), 1);
        assert_eq!(fs::read(folder.0.join(&aside[0])).unwrap(), b"garbage");
        // Nor does the damage become the last good copy.
        let backup = fs::read(sibling(&folder.file(), ".bak")).unwrap();
        assert_eq!(backup, b"{\"a\":1}");
    }

    #[test]
    fn a_missing_file_with_a_backup_comes_back() {
        let folder = Folder::new("gone");
        write_atomic(&folder.file(), b"{\"a\":1}").unwrap();
        write_atomic(&folder.file(), b"{\"a\":2}").unwrap();
        fs::remove_file(folder.file()).unwrap();
        assert_eq!(
            load_object(&folder.file()),
            Loaded::Restored(object(json!({"a": 1})))
        );
        assert_eq!(fs::read(folder.file()).unwrap(), b"{\"a\":1}");
    }

    #[test]
    fn damage_to_both_copies_keeps_the_file_and_finds_nothing() {
        let folder = Folder::new("both");
        fs::write(folder.file(), b"{").unwrap();
        fs::write(sibling(&folder.file(), ".bak"), b"[").unwrap();
        assert_eq!(load_object(&folder.file()), Loaded::Damaged);
        assert_eq!(folder.aside().len(), 1);
    }

    #[test]
    fn files_that_are_not_json_just_rotate() {
        let folder = Folder::new("text");
        write_atomic(&folder.file(), b"one").unwrap();
        write_atomic(&folder.file(), b"two").unwrap();
        assert!(folder.aside().is_empty());
        assert_eq!(fs::read(sibling(&folder.file(), ".bak")).unwrap(), b"one");
    }

    #[test]
    fn repeated_damage_never_reuses_a_name() {
        let folder = Folder::new("twice");
        for _ in 0..3 {
            fs::write(folder.file(), b"{").unwrap();
            load_object(&folder.file());
        }
        assert_eq!(folder.aside().len(), 3);
    }

    #[test]
    fn stored_ids_are_kept_and_spaces_without_one_get_a_stable_one() {
        assert_eq!(space_ids(&[None, None]), [1, 2]);
        assert_eq!(space_ids(&[Some(500), None]), [500, 2]);
        assert_eq!(space_ids(&[None, Some(1)]), [2, 1]);
    }

    #[test]
    fn a_repeated_or_empty_id_gets_replaced() {
        assert_eq!(space_ids(&[Some(7), Some(7)]), [7, 2]);
        assert_eq!(space_ids(&[Some(0)]), [1]);
    }

    #[test]
    fn new_space_ids_do_not_repeat() {
        let first = new_space_id();
        let second = new_space_id();
        assert!(second > first);
        assert!(first > 1 << 32, "well clear of ids from a list position");
    }

    #[test]
    fn setting_aside_takes_the_backup_along() {
        let folder = Folder::new("set-aside");
        let path = folder.0.join("session.json");
        fs::write(&path, "{\"new\":1}").unwrap();
        fs::write(sibling(&path, ".bak"), "{\"old\":1}").unwrap();
        let aside = set_aside(&path).unwrap();
        assert!(matches!(load_object(&path), Loaded::Missing));
        // Kept, under names that say why.
        assert_eq!(fs::read_to_string(&aside).unwrap(), "{\"new\":1}");
        let names = folder.names();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|name| name.contains(".set-aside-")));
    }

    fn parse(text: &str) -> (Vec<SavedSpace>, usize) {
        parse_spaces(&serde_json::from_str(text).unwrap())
    }

    #[test]
    fn a_file_with_flat_pins_keeps_loading() {
        let (spaces, current) = parse(
            r#"{"spaces":[{"name":"Work","icon":"","pinned_tabs":[
                {"url":"https://a.example/","title":"A"},
                {"url":"https://b.example/","title":"B"}]}],"current_space":0}"#,
        );
        assert_eq!(current, 0);
        let urls: Vec<_> = spaces[0].pins.iter().map(|pin| pin.url.as_str()).collect();
        assert_eq!(urls, ["https://a.example/", "https://b.example/"]);
        assert!(spaces[0].pins.iter().all(|pin| pin.folder.is_none()));
        assert!(spaces[0].folders.is_empty());
        assert_eq!(spaces[0].profile, None);
    }

    #[test]
    fn each_space_keeps_its_own_favorites() {
        let (spaces, _) = parse(
            r#"{"spaces":[
                {"name":"Personal","favorites":[{"url":"https://home.example/"}]},
                {"name":"Work","profile":"work","favorites":[{"url":"https://work.example/"}]}
            ],"current_space":0}"#,
        );
        assert_eq!(spaces[0].favorites[0].url, "https://home.example/");
        assert_eq!(spaces[1].favorites[0].url, "https://work.example/");
        assert_eq!(spaces[0].favorites.len() + spaces[1].favorites.len(), 2);
    }

    #[test]
    fn favorites_once_shared_go_to_a_space_in_their_profile() {
        let (spaces, _) = parse(
            r#"{"spaces":[
                {"name":"Personal"},
                {"name":"Work","profile":"work"},
                {"name":"Other","profile":"other"}
            ],"current_space":2,"favorites":[
                {"url":"https://work.example/","profile":"work"},
                {"url":"https://home.example/"},
                {"url":"https://gone.example/","profile":"gone"}
            ]}"#,
        );
        let urls = |index: usize| -> Vec<&str> {
            spaces[index]
                .favorites
                .iter()
                .map(|pin| pin.url.as_str())
                .collect()
        };
        assert_eq!(urls(0), ["https://home.example/"]);
        assert_eq!(urls(1), ["https://work.example/"]);
        // A profile no space has: the space showing takes it.
        assert_eq!(urls(2), ["https://gone.example/"]);
    }

    #[test]
    fn a_file_from_before_spaces_keeps_loading() {
        let (spaces, _) = parse(r#"{"pinned_tabs":[{"url":"https://a.example/"}]}"#);
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].pins[0].url, "https://a.example/");
        assert!(spaces[0].folders.is_empty());
    }

    #[test]
    fn folders_and_profiles_come_back_as_saved() {
        let folders = folders_json(&[SavedFolder {
            id: 7,
            parent: None,
            name: "Reading".into(),
            collapsed: true,
        }]);
        let pins = pins_json(&[SavedPin {
            url: "https://a.example/".into(),
            title: "A".into(),
            name: Some("Mail".into()),
            favicon: None,
            folder: Some(7),
            profile: None,
        }]);
        let file = serde_json::json!({ "spaces": [{
            "name": "Work",
            "folders": folders,
            "pinned_tabs": pins,
            "profile": "Work",
        }]});
        let (spaces, _) = parse(&file.to_string());
        let space = &spaces[0];
        assert_eq!(space.pins[0].folder, Some(7));
        assert_eq!(space.pins[0].name.as_deref(), Some("Mail"));
        assert_eq!(space.profile.as_deref(), Some("Work"));
        let folder = &space.folders[0];
        assert_eq!((folder.id, folder.collapsed), (7, true));
        assert_eq!(folder.name, "Reading");
    }

    #[test]
    fn a_favorite_keeps_its_profile() {
        let pins = pins_json(&[SavedPin {
            url: "https://a.example/".into(),
            title: String::new(),
            name: None,
            favicon: None,
            folder: None,
            profile: Some("Work".into()),
        }]);
        let read = read_pins(Some(&Value::Array(pins)));
        assert_eq!(read[0].profile.as_deref(), Some("Work"));
    }

    #[test]
    fn a_file_without_a_version_is_version_1() {
        assert_eq!(version_of(&object(json!({ "spaces": [] }))), 1);
        assert_eq!(version_of(&object(json!({ "version": 3 }))), 3);
    }

    #[test]
    fn saving_spaces_keeps_what_this_build_does_not_know() {
        let mut prefs = object(json!({
            "version": 1,
            "sidebar_width": 240,
            "from_the_future": { "a": 1 },
            "spaces": [
                { "id": 5, "name": "Work", "glyph": "star", "pinned_tabs": [] },
                { "name": "Old", "layout": "grid" },
            ],
        }));
        let (mut spaces, current) = parse_spaces(&prefs);
        spaces[0].name = "Job".into();
        put_spaces(&mut prefs, &spaces, current);
        assert_eq!(prefs["from_the_future"], json!({ "a": 1 }));
        assert_eq!(prefs["sidebar_width"], json!(240));
        let saved = prefs["spaces"].as_array().unwrap();
        assert_eq!(saved[0]["name"], "Job");
        assert_eq!(saved[0]["glyph"], "star");
        // One saved before spaces had ids is found by the id it was read with.
        assert_eq!(saved[1]["layout"], "grid");
        assert_eq!(saved[1]["id"], json!(spaces[1].id));
        // And back again: what was read is what was saved.
        let (again, _) = parse_spaces(&prefs);
        assert_eq!(again[0].name, "Job");
        assert_eq!(again[1].name, "Old");
    }

    #[test]
    fn a_space_taken_away_takes_its_unknown_fields_with_it() {
        let mut prefs = object(json!({
            "spaces": [{ "id": 1, "name": "A", "x": 1 }, { "id": 2, "name": "B", "y": 2 }],
        }));
        let (spaces, _) = parse_spaces(&prefs);
        put_spaces(&mut prefs, &spaces[1..], 0);
        let saved = prefs["spaces"].as_array().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0]["y"], 2);
        assert!(saved[0].get("x").is_none());
    }

    #[test]
    fn a_versioned_save_stamps_the_version_and_keeps_unknown_keys() {
        let folder = Folder::new("versioned");
        let path = folder.file();
        fs::write(&path, r#"{"unknown":[1,2],"sidebar_width":200}"#).unwrap();
        let mut prefs = load_object(&path).into_map();
        prefs.insert("sidebar_width".into(), json!(300));
        write_versioned(&path, prefs, 1).unwrap();
        let saved = load_object(&path).into_map();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["unknown"], json!([1, 2]));
        assert_eq!(saved["sidebar_width"], 300);
        // Nothing to set aside for a file of this build's own version.
        assert!(!folder.names().iter().any(|name| name.ends_with(".v1")));
    }

    #[test]
    fn a_file_from_a_newer_version_is_copied_aside_before_it_is_saved_over() {
        let folder = Folder::new("newer");
        let path = folder.file();
        let newer = r#"{"version":7,"renamed_field":"precious"}"#;
        fs::write(&path, newer).unwrap();
        let mut prefs = load_object(&path).into_map();
        prefs.insert("sidebar_width".into(), json!(300));
        write_versioned(&path, prefs, 1).unwrap();
        let aside = sibling(&path, ".v7");
        assert_eq!(fs::read_to_string(&aside).unwrap(), newer);
        let saved = load_object(&path).into_map();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["renamed_field"], "precious");
        // The next save is over this build's own file: the copy stays as it was.
        write_versioned(&path, saved, 1).unwrap();
        assert_eq!(fs::read_to_string(&aside).unwrap(), newer);
    }

    fn named_space(id: u64, name: &str) -> SavedSpace {
        SavedSpace {
            id,
            name: name.into(),
            icon: String::new(),
            theme: crate::style::theme_preset(0),
            pins: Vec::new(),
            favorites: Vec::new(),
            folders: Vec::new(),
            pins_collapsed: false,
            profile: None,
        }
    }

    #[test]
    fn an_older_save_of_the_spaces_never_lands_over_a_newer_one() {
        let folder = Folder::new("spaces-order");
        let path = folder.file();
        let (older, newer) = (next_spaces_save(), next_spaces_save());
        write_spaces_at(&path, newer, &[named_space(1, "Newer")], 0).unwrap();
        write_spaces_at(&path, older, &[named_space(1, "Older")], 0).unwrap();
        let (spaces, _) = parse_spaces(&load_object(&path).into_map());
        assert_eq!(spaces[0].name, "Newer");
    }

    #[test]
    fn a_waiting_save_of_the_spaces_is_replaced_by_the_next() {
        // The only test that queues: the queue is the process's.
        assert!(queue_spaces(vec![named_space(1, "First")], 0));
        assert!(!queue_spaces(vec![named_space(1, "Second")], 0));
        let (spaces, _) = spaces();
        assert_eq!(spaces[0].name, "Second");
        let taken = lock(&PENDING_SPACES).take().unwrap();
        assert_eq!(taken.spaces[0].name, "Second");
    }

    #[test]
    fn an_icon_is_written_only_when_it_is_a_new_one() {
        let folder = Folder::new("icons");
        let path = folder.0.join("icon.png");
        let pixels = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]));
        let icon = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)]));
        assert!(!icon_is_saved(&path, &icon));
        note_icon_saved(path.clone(), &icon);
        assert!(icon_is_saved(&path, &icon));
        // The same pixels from a page loading again are another image.
        let again = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255])),
        )]));
        assert!(!icon_is_saved(&path, &again));
        // What was read from the file counts as written.
        save_favicon(&again, &path).unwrap();
        let read = load_favicon(&path).unwrap();
        assert!(icon_is_saved(&path, &read));
    }

    #[test]
    fn a_space_s_look_is_read_without_its_icons() {
        let prefs = object(json!({
            "spaces": [{ "id": 4, "name": "Work", "theme": 2, "pinned_tabs": [{"url": "https://a.example/"}] }],
            "current_space": 0,
        }));
        let (spaces, current) = parse_spaces_only(&prefs, Icons::Skip);
        assert_eq!((spaces[0].id, current), (4, 0));
        assert!(spaces[0].theme == crate::style::theme_preset(2));
        assert!(spaces[0].pins[0].favicon.is_none());
    }

    #[test]
    fn chromium_s_last_profile_goes_back_to_default() {
        let mut state = serde_json::json!({
            "profile": { "last_used": "profile-shace", "last_active_profiles": ["profile-shace"], "info_cache": {} }
        });
        assert!(point_at_default(&mut state));
        assert_eq!(state["profile"]["last_used"], "Default");
        assert_eq!(
            state["profile"]["last_active_profiles"],
            serde_json::json!([])
        );
        assert_eq!(state["profile"]["info_cache"], serde_json::json!({}));
        assert!(!point_at_default(&mut state));
        assert!(!point_at_default(&mut serde_json::json!({})));
    }
}
