//! Installing Chrome extensions.
//!
//! Chromium's extension system runs inside Orbit and works on its pages, but it
//! only ever loads an extension from a folder, and forgets it at exit. So each
//! installed extension is a folder of ours under the profile, loaded again at
//! every launch. It is a copy of the original with the bridge added, which
//! fills in what Chromium needs a tab strip for: see `extensions/shim.js`.
//!
//! The running side lives in `browser/extensions.rs`.

pub mod access;
pub mod commands;
mod crx;
pub mod identity;
pub mod menus;
mod updates;

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use access::Access;
use crx::{check_zip, id_of_key, open_crx};
use updates::compare;

/// Where the bridge goes in an extension. Chromium reserves names starting
/// with an underscore.
const BRIDGE_DIR: &str = "orbit_bridge";
const SHIM: &str = include_str!("extensions/shim.js");
const HOST_SCRIPT: &str = include_str!("extensions/host.js");
const HOST_PAGE: &str = concat!(
    "<!doctype html><title>",
    crate::brand::short_name!(),
    "</title><script src=\"host.js\"></script>\n"
);
const WORKER_WRAPPER: &str = "orbit_worker.js";
/// What the bridge's folder, the worker's wrapper, its first line and the
/// browser's own extension's folder were called while the browser was Bark.
/// Only read, to bring what that browser installed over to these names: see
/// [`rename_old_bridge`].
const OLD_BRIDGE_DIR: &str = "bark_bridge";
const OLD_WORKER_WRAPPER: &str = "bark_worker.js";
const OLD_STAMP: &str = "// Bark's bridge ";
const OLD_CORE_DIR: &str = "bark-core";
const MANIFEST_BACKUP: &str = "manifest.original.json";
/// The folder of Orbit's own extension.
const CORE_DIR: &str = "orbit-core";
/// Orbit's own extension. `debugger` tells the browser which tab id each page
/// has, `management` turns extensions on and off, `history` and `browsingData`
/// are what Orbit's pages show and clear, and `privacy` is the Settings page's
/// switches. All of it is far too strong to hand to other extensions, so this
/// one has it, and does only that. A script of anyone else's in here would own
/// the browser, hence the policy.
///
/// `key` fixes its id at [`CORE_ID`]. Without one, Chromium makes the id of an
/// unpacked extension from its folder's path, and moving the profile would
/// give it a new id and leave its storage behind. Only the public half is
/// here: an unpacked extension is never signed, so the private one was thrown
/// away once the id was made.
fn core_manifest() -> String {
    json!({
        "manifest_version": 3,
        "name": crate::brand::SHORT_NAME,
        "version": "1",
        "key": CORE_KEY,
        "permissions": ["debugger", "management", "history", "browsingData", "privacy"],
        "content_security_policy": {
            "extension_pages": "script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
        },
    })
    .to_string()
}
/// The public key in [`core_manifest`], as base64 DER SubjectPublicKeyInfo.
const CORE_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmPxl/SaCdNvy+XU+KF/wCAINPDfnDKrk+jHChRqtzrIrvIg4ViKDEMvtv8S/yKoPGUVYAUkinZLBpoARucSqMErSOSpyY54VFVR5m+8dp2JAmx0a6vw6T/mT8YTimdVvsoV/fKTx6Uilj+ISWL3WcPi1+4S6g3b0oPCwN9UqC1X3Xdg/BNq7yXxh7vyL4yCDWnG11FCppcrznsfD21jmHkgiS00cemnmKuH88tE1V9AaJw5gxoQBowLDGlFhbvU7hH+MUa/Z24njZv6xbcJIAtC0HMsdal0V9U1Vdl0pNL25ZeyFOAUs1/WpYT6tUj6JTkuRAM6cQwC5fImBamrbRQIDAQAB";
/// The id Chromium gives Orbit's own extension, which [`CORE_KEY`] decides.
/// Its pages' real addresses are made of it.
pub const CORE_ID: &str = "eaeakgfkglejjkogeeofpjipolgpfmgo";
const CORE_SCRIPT: &str = include_str!("extensions/core.js");
/// A page with nothing in it but its title, which only an extension's own
/// origin can serve. It tells whether extensions reached a profile.
const PROBE_PAGE: &str = "<!doctype html><title>orbit-extensions-reached-here</title>\n";
/// Where that page is, within Orbit's own extension, and the title it shows.
pub const PROBE_PATH: &str = "orbit_bridge/probe.html";
pub const PROBE_TITLE: &str = "orbit-extensions-reached-here";
/// The files of Orbit's own pages, within its own extension.
const PAGE_FILES: &[(&str, &str)] = &[
    ("page.js", include_str!("extensions/page.js")),
    ("page.css", include_str!("extensions/page.css")),
    ("manage.html", include_str!("extensions/manage.html")),
    ("manage.js", include_str!("extensions/manage.js")),
    ("manage.css", include_str!("extensions/manage.css")),
    ("settings.html", include_str!("extensions/settings.html")),
    ("settings.js", include_str!("extensions/settings.js")),
    ("settings.css", include_str!("extensions/settings.css")),
    ("history.html", include_str!("extensions/history.html")),
    ("history.css", include_str!("extensions/history.css")),
    ("history.js", include_str!("extensions/history.js")),
    ("downloads.html", include_str!("extensions/downloads.html")),
    ("downloads.js", include_str!("extensions/downloads.js")),
    ("reader.html", include_str!("extensions/reader.html")),
    ("reader.js", include_str!("extensions/reader.js")),
    ("welcome.html", include_str!("extensions/welcome.html")),
    ("welcome.js", include_str!("extensions/welcome.js")),
    ("welcome.css", include_str!("extensions/welcome.css")),
    ("planet.js", include_str!("extensions/planet.js")),
    ("about.html", include_str!("extensions/about.html")),
    ("about.js", include_str!("extensions/about.js")),
    ("probe.html", PROBE_PAGE),
];
/// Orbit's pages: what follows `orbit://`, and the page's own file.
const PAGES: &[(&str, &str)] = &[
    ("extensions", "manage.html"),
    ("settings", "settings.html"),
    ("history", "history.html"),
    ("downloads", "downloads.html"),
    ("reader", "reader.html"),
    ("welcome", "welcome.html"),
    ("about", "about.html"),
];
/// Set once Chromium has loaded Orbit's own extension: before that its pages
/// have nothing to load from.
static CORE_LOADED: OnceLock<()> = OnceLock::new();
/// In an extension's folder, once the user has turned it off.
const DISABLED_MARKER: &str = "orbit_disabled";
/// The same, from while the browser was Bark.
const OLD_DISABLED_MARKER: &str = "bark_disabled";

fn has_disabled_marker(dir: &Path) -> bool {
    [DISABLED_MARKER, OLD_DISABLED_MARKER]
        .iter()
        .any(|marker| dir.join(marker).exists())
}

fn remove_disabled_marker(dir: &Path) {
    for marker in [DISABLED_MARKER, OLD_DISABLED_MARKER] {
        fs::remove_file(dir.join(marker)).ok();
    }
}
/// Which spaces' profiles have which extensions: see [`Members`].
const MEMBERS_FILE: &str = "spaces.json";
/// What each profile last ran: see [`changed_since_run`].
const RAN_FILE: &str = "ran.json";
/// The folders the browser itself installed: see [`installed_dirs`].
const INSTALLED_FILE: &str = "installed.json";
/// The schema version of [`INSTALLED_FILE`].
const INSTALLED_VERSION: u64 = 1;
/// The most a Web Store download may be.
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
/// The most the Store's answer to an update check may be.
const MAX_UPDATE_ANSWER: u64 = 1024 * 1024;
/// Asks the Web Store for the current package of an extension.
const STORE_DOWNLOAD: &str = "https://clients2.google.com/service/update2/crx?response=redirect&prodversion=158.0.0.0&acceptformat=crx3&x=id%3D";
/// The ad blocker Orbit goes with.
pub const UBLOCK_LITE: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
/// Which pinned extensions show beside the address, by folder.
const PINS_FILE: &str = "pins.json";
/// Password managers' helper apps, under the names their extensions ask for.
const NATIVE_HOSTS: [&str; 3] = [
    "com.1password.1password",
    "com.1password.1password7",
    "com.8bit.bitwarden",
];
/// Where those helpers register themselves: they know the big browsers, not
/// Orbit, which looks only in `NativeMessagingHosts` in its own profile.
const NATIVE_HOST_FOLDERS: [&str; 4] = [
    "Google/Chrome/NativeMessagingHosts",
    "Chromium/NativeMessagingHosts",
    "BraveSoftware/Brave-Browser/NativeMessagingHosts",
    "Microsoft Edge/NativeMessagingHosts",
];

/// A Manifest V3 extension that does the job of one Chromium no longer runs.
pub struct Replacement {
    old_id: &'static str,
    pub id: &'static str,
    pub name: &'static str,
}

const REPLACEMENTS: [Replacement; 2] = [
    Replacement {
        old_id: "cjpalhdlnbpafiamejdnhcphjbkeiagm",
        id: UBLOCK_LITE,
        name: "uBlock Origin Lite",
    },
    // EditThisCookie has no successor anyone can vouch for, and a copy on the
    // Store under its name steals logins. Cookie-Editor is open source.
    Replacement {
        old_id: "fngmhnnpilhplaeedifhccceomclgfbg",
        id: "hlkenndednhfkekhgcdicdfddnkalmdm",
        name: "Cookie-Editor",
    },
];

/// An extension, as its manifest describes it.
#[derive(Clone, Debug)]
pub struct Info {
    /// The folder it is, or will be, loaded from.
    pub dir: PathBuf,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Whether the user has it turned on.
    pub enabled: bool,
    /// The largest icon it has.
    pub icon: Option<PathBuf>,
    /// The page its toolbar button opens, relative to the folder.
    pub popup: Option<String>,
    pub side_panel: Option<String>,
    pub options: Option<String>,
    /// What it asks to do, in words, for the install prompt.
    pub abilities: Vec<&'static str>,
    /// Every permission and site pattern it declares, which is what an update
    /// is held against: the words above are too coarse for that.
    pub reach: Vec<String>,
    /// What it declared, which is what the bridge lets it do.
    pub access: Access,
    pub commands: Vec<commands::Command>,
    /// `oauth2` from the manifest: the client and scopes it signs in with.
    pub oauth2: Option<(String, Vec<String>)>,
}

/// The folder in the profile that installed extensions are in.
pub const ROOT_DIR: &str = "Extensions";
/// What it was called before, which `brand.rs` moves it from.
pub const OLD_ROOT_DIR: &str = "Bark Extensions";

fn root() -> Option<PathBuf> {
    Some(crate::prefs::profile_dir()?.join(ROOT_DIR))
}

/// What the pages' `{{…}}` placeholders stand for: the browser's name, so it
/// is spelled out only in `brand.rs`, and what the About page shows.
fn placeholders() -> [(&'static str, String); 9] {
    let (cef, chromium) = gpui_cef::engine_version().unwrap_or(("unknown", "unknown"));
    [
        ("{{name}}", crate::brand::NAME.into()),
        ("{{short_name}}", crate::brand::SHORT_NAME.into()),
        ("{{version}}", env!("CARGO_PKG_VERSION").into()),
        ("{{cef_version}}", cef.into()),
        ("{{chromium_version}}", chromium.into()),
        ("{{license}}", crate::brand::LICENSE.into()),
        // Empty while there is none, and about.js hides its row.
        (
            "{{source_url}}",
            crate::brand::SOURCE_URL.unwrap_or_default().into(),
        ),
        ("{{website_url}}", crate::brand::WEBSITE_URL.into()),
        ("{{scheme}}", crate::brand::SCHEME.into()),
    ]
}

/// A page file with its placeholders filled in.
fn filled_in(text: &str) -> String {
    placeholders()
        .iter()
        .fold(text.to_string(), |text, (placeholder, value)| {
            text.replace(placeholder, value)
        })
}

/// Writes Orbit's own extension, in this version of Orbit's form.
pub fn write_core() -> Result<(), String> {
    let root = root().ok_or("no home folder")?;
    // Under its old name it is a second folder with this extension's id.
    // Nothing is kept in it: all of it is written again below.
    fs::remove_dir_all(root.join(OLD_CORE_DIR)).ok();
    let dir = root.join(CORE_DIR);
    let bridge = dir.join(BRIDGE_DIR);
    fs::create_dir_all(&bridge).map_err(|error| error.to_string())?;
    let page_files = PAGE_FILES
        .iter()
        .map(|(name, content)| (bridge.join(name), filled_in(content)));
    // The icons Settings offers, as pictures for it to show.
    let icons = crate::app_icon::ICONS.iter().map(|icon| {
        let file = bridge.join(crate::app_icon::page_file(icon.id));
        (file, icon.svg.to_string())
    });
    for (path, content) in [
        (dir.join("manifest.json"), core_manifest()),
        (bridge.join("host.html"), HOST_PAGE.to_string()),
        (bridge.join("host.js"), CORE_SCRIPT.to_string()),
    ]
    .into_iter()
    .chain(page_files)
    .chain(icons)
    {
        // Nearly always what is there already. Reading it is cheaper than
        // writing it, and a file left alone keeps its date, so nothing that
        // watches these takes them for changed at every start.
        if fs::read(&path).is_ok_and(|on_disk| on_disk == content.as_bytes()) {
            continue;
        }
        fs::write(path, content).map_err(|error| error.to_string())?;
    }
    refresh_bridges();
    Ok(())
}

/// Installed extensions hold a copy of the bridge from whichever Orbit added
/// it, and it has to match the browser it now runs in.
fn refresh_bridges() {
    for dir in installed_dirs().iter().filter(|dir| !is_core(dir)) {
        // The bridge first, and whatever the renaming comes to: an extension
        // whose pages name a bridge that is not there does not start.
        let updated = write_bridge(dir).and_then(|()| {
            if let Err(error) = rename_old_bridge(dir) {
                log::warn!("could not rename the bridge in {}: {error}", dir.display());
            }
            restamp_worker(dir)
        });
        if let Err(error) = updated {
            log::warn!("could not update the bridge in {}: {error}", dir.display());
        }
    }
}

/// Brings an extension installed while the browser was Bark over to this
/// one's names: the script tag in its pages, the worker's wrapper, and the
/// bridge's folder. The folder goes last, so one that stopped part way is
/// taken up again at the next launch.
fn rename_old_bridge(dir: &Path) -> Result<(), String> {
    let old_bridge = dir.join(OLD_BRIDGE_DIR);
    if !old_bridge.exists() {
        return Ok(());
    }
    let old_shim = format!("/{OLD_BRIDGE_DIR}/shim.js");
    let shim = format!("/{BRIDGE_DIR}/shim.js");
    let old_tag = format!("<script src=\"{old_shim}\"></script>");
    let tag = format!("<script src=\"{shim}\"></script>");

    let mut found = Vec::new();
    files(dir, &mut found)?;
    for file in found {
        let is_html = file.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        });
        if !is_html || file.starts_with(&old_bridge) {
            continue;
        }
        let html = fs::read(&file).map_err(|error| error.to_string())?;
        // Only where `with_shim` put it: at most once, and first.
        let Some(at) = html
            .windows(old_tag.len())
            .position(|window| window == old_tag.as_bytes())
        else {
            continue;
        };
        let renamed = [&html[..at], tag.as_bytes(), &html[at + old_tag.len()..]].concat();
        fs::write(&file, renamed).map_err(|error| error.to_string())?;
    }

    let mut manifest = read_manifest(dir)?;
    let worker = manifest
        .get("background")
        .and_then(|background| background["service_worker"].as_str())
        .and_then(manifest_path)
        .filter(|worker| Path::new(worker).file_name() == Some(OLD_WORKER_WRAPPER.as_ref()));
    if let Some(worker) = worker {
        let text = fs::read_to_string(dir.join(&worker)).map_err(|error| error.to_string())?;
        // `restamp_worker` puts this version's first line there.
        let body = match text.strip_prefix(OLD_STAMP) {
            Some(rest) => rest.split_once('\n').map_or("", |(_, body)| body),
            None => &text,
        };
        let renamed = Path::new(&worker).with_file_name(WORKER_WRAPPER);
        fs::write(dir.join(&renamed), body.replace(&old_shim, &shim))
            .map_err(|error| error.to_string())?;
        manifest["background"]["service_worker"] = renamed.to_string_lossy().into_owned().into();
        fs::write(
            dir.join("manifest.json"),
            Value::Object(manifest).to_string(),
        )
        .map_err(|error| error.to_string())?;
        fs::remove_file(dir.join(&worker)).ok();
    }
    fs::remove_dir_all(&old_bridge).map_err(|error| error.to_string())
}

/// The first line of a service worker's wrapper, which names the shim it
/// loads. Chromium keeps a worker's scripts from when it was first installed,
/// and looks at the rest again only when the worker's own file changes: a
/// new shim has to change this line, or the worker keeps the old one.
fn worker_stamp() -> String {
    let digest = Sha256::digest(SHIM.as_bytes());
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("// Orbit's bridge {hex}\n")
}

/// Puts [`worker_stamp`] in an installed extension's worker wrapper.
fn restamp_worker(dir: &Path) -> Result<(), String> {
    let manifest = read_manifest(dir)?;
    // `get`: indexing a map by a key it lacks panics, and an extension need
    // not have a background at all.
    let Some(worker) = manifest
        .get("background")
        .and_then(|background| background["service_worker"].as_str())
        .and_then(manifest_path)
        .filter(|worker| Path::new(worker).file_name() == Some(WORKER_WRAPPER.as_ref()))
    else {
        return Ok(());
    };
    let path = dir.join(worker);
    let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let body = match text.strip_prefix("// Orbit's bridge ") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, body)| body),
        None => &text,
    };
    let stamped = format!("{}{body}", worker_stamp());
    if stamped != text {
        fs::write(&path, stamped).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn write_bridge(dir: &Path) -> Result<(), String> {
    let bridge = dir.join(BRIDGE_DIR);
    fs::create_dir_all(&bridge).map_err(|error| error.to_string())?;
    for (name, content) in [
        ("shim.js", SHIM),
        ("host.js", HOST_SCRIPT),
        ("host.html", HOST_PAGE),
    ] {
        fs::write(bridge.join(name), content).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The one script whose console lines a host page's webview takes as
/// messages: `host.js` in the extension's bridge folder, and only while a page
/// from that folder is showing (`gpui_cef::trusted_payload`). For `orbit-core`
/// it is `core.js`, written there by [`write_core`]. Orbit's own pages reach it
/// over a `BroadcastChannel`, which only pages of its own origin can join,
/// and it is what writes their requests to the console.
pub fn host_message_source(id: &str) -> String {
    format!("chrome-extension://{id}/{BRIDGE_DIR}/host.js")
}

/// Notes that Chromium has loaded Orbit's own extension, under `id`. That is
/// always [`CORE_ID`], which its key decides; anything else means the key did
/// not take, and its pages will not open.
pub fn core_loaded(id: &str) {
    if id != CORE_ID {
        log::error!("Chromium gave the browser's own extension the id {id}, not {CORE_ID}");
    }
    CORE_LOADED.get_or_init(|| ());
}

/// Where Orbit's own extension's files are, once it has loaded.
pub fn core_base() -> Option<String> {
    CORE_LOADED.get()?;
    Some(format!("chrome-extension://{CORE_ID}/"))
}

fn page_url_in(core: &str, name: &str) -> Option<String> {
    let (page, query) = name
        .split_once('?')
        .map_or((name, None), |(a, b)| (a, Some(b)));
    let (_, file) = PAGES.iter().find(|(known, _)| *known == page)?;
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    Some(format!(
        "chrome-extension://{core}/{BRIDGE_DIR}/{file}{query}"
    ))
}

/// The real address of one of Orbit's pages: `page_url("history")` is what
/// `orbit://history` shows. `None` until orbit-core has loaded, or if there is
/// no such page. A query after the name goes along with it.
pub fn page_url(name: &str) -> Option<String> {
    CORE_LOADED.get()?;
    page_url_in(CORE_ID, name)
}

/// The file and what follows it, of a page of Orbit's own extension at `url`,
/// whichever id that extension had: `("history.html", "?q")`. Only the
/// pages, never the hidden page or the bridge every extension has.
fn page_file_of(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("chrome-extension://")?;
    let (id, path) = rest.split_once('/')?;
    // Under either name: pins and sessions saved while the browser was Bark
    // have the old one.
    let path = [BRIDGE_DIR, OLD_BRIDGE_DIR]
        .iter()
        .find_map(|dir| path.strip_prefix(dir)?.strip_prefix('/'))?;
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let (file, rest) = path.split_at(end);
    let known = PAGES.iter().any(|(_, page)| *page == file);
    (is_extension_id(id) && known).then_some((file, rest))
}

fn own_address_in(core: &str, url: &str) -> Option<String> {
    let path = url
        .strip_prefix("chrome-extension://")?
        .strip_prefix(core)?
        .strip_prefix('/')?
        .strip_prefix(BRIDGE_DIR)?
        .strip_prefix('/')?;
    let file = path.split(['?', '#']).next()?;
    let (name, _) = PAGES.iter().find(|(_, known)| *known == file)?;
    Some(format!("{}://{name}", crate::brand::SCHEME))
}

/// What to show for an address: the `orbit://` name of Orbit's own pages, and
/// anything else as it is.
pub fn display_url(url: &str) -> String {
    own_address_in(CORE_ID, url).unwrap_or_else(|| url.to_string())
}

/// An address saved by an earlier version, as this one would save it. Orbit's
/// own extension had an id made from its folder's path until it had a key,
/// so its pages' addresses in pins and sessions have the old id in them; and
/// an `orbit://` or `bark://` name stands for the page's real address.
/// Anything else is left as it is.
pub fn current_address(url: &str) -> String {
    let named = crate::url::own_page(url).and_then(|name| page_url_in(CORE_ID, name));
    let moved = || {
        let (file, rest) = page_file_of(url)?;
        Some(format!(
            "chrome-extension://{CORE_ID}/{BRIDGE_DIR}/{file}{rest}"
        ))
    };
    named.or_else(moved).unwrap_or_else(|| url.to_string())
}

/// Whether an address is the hidden page of Orbit's own extension, the only
/// page whose word the browser takes for what Orbit's pages ask.
pub fn is_core_host(url: &str) -> bool {
    CORE_LOADED.get().is_some()
        && url == format!("chrome-extension://{CORE_ID}/{BRIDGE_DIR}/host.html")
}

/// Whether an extension folder is Orbit's own, which the user never sees.
pub fn is_core(dir: &Path) -> bool {
    dir.file_name().is_some_and(|name| name == CORE_DIR)
}

/// The folders of everything to load at launch: what is on in at least one
/// profile. Chromium loads each into every profile, and a profile's own copy
/// of Orbit's extension turns off there what that profile does not have. One
/// turned off everywhere stays out, so it never touches a page, and its data
/// stays where it is.
pub fn enabled_dirs() -> Vec<PathBuf> {
    let mut dirs = installed_dirs();
    dirs.retain(|dir| is_core(dir) || members(dir).values().any(|on| *on));
    dirs
}

/// Which profiles have an extension, and whether it is on in each, as
/// profile key ([`MAIN_PROFILE`] or a profile's folder name) to on.
pub type Members = BTreeMap<String, bool>;

/// The main profile's key in [`Members`].
pub const MAIN_PROFILE: &str = "";

/// Kept beside the extensions' folders, so an update, which replaces a
/// folder, leaves it be.
fn members_path(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.join(MEMBERS_FILE))
}

/// What each profile last started of each extension: a hash of its manifest,
/// by profile key and folder. See [`changed_since_run`].
type Ran = BTreeMap<String, BTreeMap<String, String>>;

/// Beside [`MEMBERS_FILE`], for the same reason.
fn ran_path(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.join(RAN_FILE))
}

fn read_ran(dir: &Path) -> Ran {
    ran_path(dir)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// What a profile has to have started for it to run an extension as it is
/// on disk: its manifest, and what Orbit itself put in the folder. An update
/// brings a new manifest; a new Orbit brings a new bridge and a new first
/// line in the worker's wrapper ([`worker_stamp`]), without touching the
/// manifest. Each part goes in with its name and length, so no two folders
/// run together into the same text.
pub fn fingerprint(dir: &Path) -> Option<String> {
    let manifest = fs::read(dir.join("manifest.json")).ok()?;
    let mut parts = vec![("manifest.json".to_string(), manifest)];
    if let Some(wrapper) = worker_path(dir)
        .filter(|worker| Path::new(worker).file_name() == Some(WORKER_WRAPPER.as_ref()))
    {
        parts.push((
            wrapper.clone(),
            fs::read(dir.join(&wrapper)).unwrap_or_default(),
        ));
    }
    for name in ["shim.js", "host.js", "host.html"] {
        let path = format!("{BRIDGE_DIR}/{name}");
        parts.push((path.clone(), fs::read(dir.join(&path)).unwrap_or_default()));
    }
    let mut hasher = Sha256::new();
    for (name, bytes) in parts {
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    Some(
        digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// The service worker an extension's manifest names, as written in it.
pub fn worker_path(dir: &Path) -> Option<String> {
    read_manifest(dir)
        .ok()?
        .get("background")?
        .get("service_worker")?
        .as_str()
        .map(str::to_string)
}

/// How Chromium starts an extension's worker, as its manifest says: the
/// script and whether it is a module (`background.type`). Either changing
/// means the worker is started another way, which only a fresh parse of the
/// manifest picks up.
pub fn worker_launch(dir: &Path) -> Option<String> {
    let manifest = read_manifest(dir).ok()?;
    let background = manifest.get("background")?;
    let path = background.get("service_worker")?.as_str()?;
    let kind = match background.get("type").and_then(Value::as_str) {
        Some("module") => "module",
        _ => "classic",
    };
    Some(format!("{path} ({kind})"))
}

/// Whether a profile has yet to start an extension as it is on disk now.
///
/// Chromium keeps each profile's service worker registration from one launch
/// to the next, and registering the same script address again is no update
/// at all: a profile that slept through an update goes on running the old
/// worker against the new files. Only the main profile, where an update is
/// loaded live, drops it by itself. Such a profile has to turn the extension
/// off and on, which makes Chromium register the worker afresh.
///
/// A profile that has no record of one counts as having changed, so what an
/// earlier Orbit left behind is set right once.
pub fn changed_since_run(dir: &Path, profile: &str) -> bool {
    fingerprint(dir).is_some_and(|now| is_changed(&read_ran(dir), profile, &folder_key(dir), &now))
}

fn is_changed(ran: &Ran, profile: &str, key: &str, now: &str) -> bool {
    ran.get(profile)
        .and_then(|folders| folders.get(key))
        .is_none_or(|hash| hash != now)
}

/// Notes that a profile runs an extension as it was when `hash` was taken
/// ([`fingerprint`]): what it started, which the folder may have moved on
/// from since.
pub fn note_run(dir: &Path, profile: &str, hash: &str) {
    let mut ran = read_ran(dir);
    let key = folder_key(dir);
    if !is_changed(&ran, profile, &key, hash) {
        return;
    }
    ran.entry(profile.to_string())
        .or_default()
        .insert(key, hash.to_string());
    write_ran(dir, &ran);
}

/// Drops what a profile, or with `None` every profile, ran of an extension:
/// for one removed from a space, or from all of them.
pub fn forget_run(dir: &Path, profile: Option<&str>) {
    let mut ran = read_ran(dir);
    let key = folder_key(dir);
    let before = ran.clone();
    for (name, folders) in ran.iter_mut() {
        if profile.is_none_or(|profile| profile == name) {
            folders.remove(&key);
        }
    }
    ran.retain(|_, folders| !folders.is_empty());
    if ran != before {
        write_ran(dir, &ran);
    }
}

/// Drops what is recorded for folders no longer installed, and for profiles
/// that no longer have an extension: what a removal while Orbit was not
/// looking, or an older Orbit, left behind.
pub fn prune_runs() {
    let Some(root) = root() else { return };
    let marker = root.join(RAN_FILE);
    let ran = read_ran(&marker);
    let installed = installed_dirs();
    let pruned = pruned(ran.clone(), |profile, key| {
        installed
            .iter()
            .find(|dir| folder_key(dir) == key)
            .is_some_and(|dir| members(dir).contains_key(profile))
    });
    if pruned != ran {
        write_ran(&marker, &pruned);
    }
}

fn pruned(mut ran: Ran, keep: impl Fn(&str, &str) -> bool) -> Ran {
    for (profile, folders) in ran.iter_mut() {
        folders.retain(|key, _| keep(profile, key));
    }
    ran.retain(|_, folders| !folders.is_empty());
    ran
}

fn write_ran(dir: &Path, ran: &Ran) {
    let Some(path) = ran_path(dir) else { return };
    let text = serde_json::to_string_pretty(ran).unwrap_or_default();
    if let Err(error) = crate::prefs::write_atomic(&path, text.as_bytes()) {
        log::warn!("could not save which extensions each space runs: {error}");
    }
}

/// Every extension's [`Members`] in the folder `dir` is in, by folder.
fn read_members(dir: &Path) -> BTreeMap<String, Members> {
    members_path(dir)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_members(dir: &Path, all: &BTreeMap<String, Members>) {
    let Some(path) = members_path(dir) else {
        return;
    };
    let text = serde_json::to_string_pretty(all).unwrap_or_default();
    if let Err(error) = crate::prefs::write_atomic(&path, text.as_bytes()) {
        log::warn!("could not save which spaces have which extensions: {error}");
    }
}

/// One installed before spaces had extensions of their own belongs to the
/// main profile, on unless it was turned off then.
fn members_from(all: &BTreeMap<String, Members>, dir: &Path) -> Members {
    all.get(&folder_key(dir))
        .cloned()
        .unwrap_or_else(|| Members::from([(MAIN_PROFILE.to_string(), !has_disabled_marker(dir))]))
}

/// The profiles an extension is in, and whether it is on in each.
pub fn members(dir: &Path) -> Members {
    members_from(&read_members(dir), dir)
}

/// Whether a profile has an extension: on, off, or `None` if not at all.
pub fn state_in(dir: &Path, profile: &str) -> Option<bool> {
    members(dir).get(profile).copied()
}

/// Sets an extension's state in one profile: on, off, or out of it with
/// `None`. Says how many profiles still have it.
pub fn set_state_in(dir: &Path, profile: &str, state: Option<bool>) -> usize {
    let mut all = read_members(dir);
    let mut members = members_from(&all, dir);
    match state {
        Some(on) => members.insert(profile.to_string(), on),
        None => members.remove(profile),
    };
    let left = members.len();
    all.insert(folder_key(dir), members);
    write_members(dir, &all);
    // What the marker said is in the file now.
    remove_disabled_marker(dir);
    left
}

/// A new extension: in this one profile, on, and nowhere else.
pub fn set_only_in(dir: &Path, profile: &str) {
    let mut all = read_members(dir);
    all.insert(
        folder_key(dir),
        Members::from([(profile.to_string(), true)]),
    );
    write_members(dir, &all);
    remove_disabled_marker(dir);
}

/// A stable name for an extension, which unlike its id is known even when it
/// is not loaded.
pub fn folder_key(dir: &Path) -> String {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// An extension's icon as a `data:` URL: other extensions' pages cannot load
/// its files.
pub fn icon_data_url(info: &Info) -> Option<String> {
    let path = info.icon.as_ref()?;
    let bytes = fs::read(path).ok()?;
    let kind = match path.extension()?.to_string_lossy().to_lowercase().as_str() {
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        _ => return None,
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{kind};base64,{encoded}"))
}

/// The folders of everything installed, on or off: Orbit's own, and those the
/// browser's record of its installs lists at the version they were installed
/// at. A folder that turned up some other way is ignored: anything in it would
/// otherwise be loaded into every page, with no prompt, at the next launch.
pub fn installed_dirs() -> Vec<PathBuf> {
    root().map_or_else(Vec::new, |root| installed_dirs_in(&root))
}

fn installed_dirs_in(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join("manifest.json").is_file() && !is_staging(path))
        .collect();
    dirs.sort();
    let record = read_installed(root).unwrap_or_else(|| record_present(root, &dirs));
    dirs.retain(|dir| {
        if is_impostor(dir) {
            log::error!(
                "ignored the extension folder {}: it has the browser's own extension's id",
                dir.display()
            );
            return false;
        }
        let known = is_core(dir) || is_recorded_in(&record, dir);
        if !known {
            log::warn!(
                "ignored the extension folder {}: the browser did not install it",
                dir.display()
            );
        }
        known
    });
    dirs
}

/// What the browser installed, by folder, each with the version it put there.
/// A folder is named by its extension's id when it has one.
type InstalledRecord = Map<String, Value>;

fn installed_path(root: &Path) -> PathBuf {
    root.join(INSTALLED_FILE)
}

/// The record of installs in `root`, or `None` if there has never been one. A
/// damaged record with no good copy is an empty one, and is saved as one: it
/// has been moved aside, and taking its absence as "never" would trust
/// whatever is in the folder again.
fn read_installed(root: &Path) -> Option<InstalledRecord> {
    let file = match crate::prefs::load_object(&installed_path(root)) {
        crate::prefs::Loaded::Missing => return None,
        crate::prefs::Loaded::Damaged => {
            log::error!("the record of installed extensions was damaged; none will load");
            if let Err(error) = write_installed(root, Map::new()) {
                log::warn!("could not record the installed extensions: {error}");
            }
            return Some(Map::new());
        }
        loaded => loaded.into_map(),
    };
    Some(match file.get("extensions") {
        Some(Value::Object(record)) => record.clone(),
        _ => Map::new(),
    })
}

fn write_installed(root: &Path, record: InstalledRecord) -> Result<(), String> {
    let path = installed_path(root);
    let mut file = match crate::prefs::load_object(&path) {
        crate::prefs::Loaded::Missing => Map::new(),
        loaded => loaded.into_map(),
    };
    file.insert("extensions".into(), Value::Object(record));
    crate::prefs::write_versioned(&path, file, INSTALLED_VERSION).map_err(|error| error.to_string())
}

/// An extension's version as its manifest says it.
fn manifest_version(dir: &Path) -> Option<String> {
    let manifest = read_manifest(dir).ok()?;
    manifest.get("version")?.as_str().map(str::to_string)
}

fn is_recorded_in(record: &InstalledRecord, dir: &Path) -> bool {
    let recorded = record
        .get(&folder_key(dir))
        .and_then(|entry| entry["version"].as_str());
    recorded.is_some_and(|recorded| Some(recorded) == manifest_version(dir).as_deref())
}

/// Whether the browser installed what is in `dir`, at the version it has now.
fn is_recorded(dir: &Path) -> bool {
    dir.parent()
        .and_then(read_installed)
        .is_some_and(|record| is_recorded_in(&record, dir))
}

/// The one time a folder is trusted without having been installed here: the
/// first launch of a build that keeps a record. Everything already there was
/// installed by an earlier build, which kept none, and cannot be told from
/// what anything else put there. Once is accepted, so that nobody loses their
/// extensions to the update; after that, only installs are added.
fn record_present(root: &Path, dirs: &[PathBuf]) -> InstalledRecord {
    let mut record = Map::new();
    for dir in dirs.iter().filter(|dir| !is_core(dir)) {
        let Some(version) = manifest_version(dir) else {
            continue;
        };
        log::info!("recorded {} as installed", dir.display());
        record.insert(folder_key(dir), json!({ "version": version }));
    }
    if let Err(error) = write_installed(root, record.clone()) {
        log::warn!("could not record the installed extensions: {error}");
    }
    record
}

/// Adds the extension in `dir` to the record of installs, at its version now.
fn record_install(dir: &Path) -> Result<(), String> {
    let root = dir.parent().ok_or("an extension folder has no parent")?;
    let version = manifest_version(dir).ok_or("its manifest has no version")?;
    let mut record = read_installed(root).unwrap_or_default();
    record.insert(folder_key(dir), json!({ "version": version }));
    write_installed(root, record)
}

/// Takes the extension in `dir` out of the record of installs.
fn forget_install(dir: &Path) {
    let Some(root) = dir.parent() else {
        return;
    };
    let Some(mut record) = read_installed(root) else {
        return;
    };
    if record.remove(&folder_key(dir)).is_some() {
        if let Err(error) = write_installed(root, record) {
            log::warn!("could not update the installed extensions: {error}");
        }
    }
}

fn is_staging(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("staging-"))
}

fn read_manifest(dir: &Path) -> Result<Map<String, Value>, String> {
    let text = fs::read_to_string(dir.join("manifest.json"))
        .map_err(|error| format!("it has no readable manifest ({error})"))?;
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("its manifest is invalid ({error})"))
}

/// What the extension itself declared, before the bridge changed anything.
fn read_original_manifest(dir: &Path) -> Result<Map<String, Value>, String> {
    let backup = fs::read_to_string(dir.join(MANIFEST_BACKUP))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    backup.map_or_else(|| read_manifest(dir), Ok)
}

/// A path from a package or a manifest as a plain relative one, or `None` if
/// it could reach outside the folder it is meant to stay in.
pub fn clean_path(path: &str) -> Option<String> {
    if path.is_empty() || path.contains(['\\', '\0']) {
        return None;
    }
    let parts: Vec<_> = path.split('/').filter(|part| *part != ".").collect();
    let climbs = parts.iter().any(|part| part.is_empty() || *part == "..");
    (!climbs && !parts.is_empty()).then(|| parts.join("/"))
}

/// A file a manifest names, where a leading slash means the extension's root.
fn manifest_path(path: &str) -> Option<String> {
    clean_path(path.trim_start_matches('/'))
}

/// A manifest string may name a message in the extension's translations.
fn localized(dir: &Path, manifest: &Map<String, Value>, text: &str) -> String {
    let Some(key) = text
        .strip_prefix("__MSG_")
        .and_then(|rest| rest.strip_suffix("__"))
    else {
        return text.to_string();
    };
    let locale = manifest
        .get("default_locale")
        .and_then(Value::as_str)
        .and_then(clean_path)
        .unwrap_or_else(|| "en".into());
    fs::read_to_string(dir.join("_locales").join(locale).join("messages.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok())
        .and_then(|messages| {
            messages
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .and_then(|(_, message)| message.get("message")?.as_str().map(str::to_string))
        })
        .unwrap_or_else(|| key.to_string())
}

/// The largest icon in a manifest's `{"16": "a.png", ...}`, or a lone path.
fn largest_icon(icons: &Value) -> Option<String> {
    match icons {
        Value::String(path) => Some(path.clone()),
        Value::Object(sizes) => sizes
            .iter()
            .filter_map(|(size, path)| Some((size.parse::<u32>().ok()?, path.as_str()?)))
            .max_by_key(|(size, _)| *size)
            .map(|(_, path)| path.to_string()),
        _ => None,
    }
}

fn strings(manifest: &Map<String, Value>, key: &str) -> Vec<String> {
    manifest
        .get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// What the install prompt says for each permission that gets words.
const PERMISSION_WORDS: [(&str, &str); 16] = [
    ("tabs", "see your open tabs"),
    ("history", "read your history"),
    ("bookmarks", "read your bookmarks"),
    ("cookies", "read your cookies"),
    ("webRequest", "watch your web traffic"),
    ("webNavigation", "see where your tabs go"),
    ("pageCapture", "save whole pages"),
    ("tabCapture", "record your tabs"),
    ("desktopCapture", "record your screen"),
    ("downloads", "manage your downloads"),
    ("browsingData", "clear your browsing data"),
    ("clipboardRead", "read your clipboard"),
    ("nativeMessaging", "talk to apps on this Mac"),
    ("debugger", "debug your pages"),
    ("management", "manage your other extensions"),
    ("proxy", "route your traffic"),
];

/// The sites its content scripts run on.
fn script_sites(manifest: &Map<String, Value>) -> Vec<String> {
    let scripts = manifest.get("content_scripts").and_then(Value::as_array);
    scripts
        .into_iter()
        .flatten()
        .filter_map(|script| script["matches"].as_array())
        .flatten()
        .filter_map(|site| site.as_str().map(str::to_string))
        .collect()
}

fn reach(manifest: &Map<String, Value>) -> Vec<String> {
    let mut reach = strings(manifest, "permissions");
    reach.extend(strings(manifest, "host_permissions"));
    reach.extend(script_sites(manifest));
    reach.sort_unstable();
    reach.dedup();
    reach
}

fn abilities(manifest: &Map<String, Value>) -> Vec<&'static str> {
    let permissions = strings(manifest, "permissions");
    let hosts = strings(manifest, "host_permissions");
    let script_sites = script_sites(manifest);
    let scripts_everywhere = script_sites.iter().any(|site| is_every_site(site));
    let has = |name: &str| permissions.iter().any(|permission| permission == name);
    let mut abilities = Vec::new();
    // With `scripting`, Orbit grants activeTab as every site: see `add_bridge`.
    if active_tab_needs_every_site(manifest)
        || scripts_everywhere
        || hosts.iter().any(|host| is_every_site(host))
    {
        abilities.push("read and change everything on every site");
    } else if !hosts.is_empty() || !script_sites.is_empty() {
        abilities.push("read and change some sites");
    }
    if has("activeTab") {
        abilities.push("see the page you use it on");
    }
    for (permission, words) in PERMISSION_WORDS {
        if has(permission) {
            abilities.push(words);
        }
    }
    abilities
}

/// A page a manifest names, if it stays inside the extension.
fn page(path: Option<&str>) -> Option<&str> {
    path.filter(|page| manifest_path(page).is_some())
}

fn is_every_site(pattern: &str) -> bool {
    matches!(
        pattern,
        "<all_urls>" | "*://*/*" | "http://*/*" | "https://*/*"
    )
}

/// activeTab means "the page I was clicked on". Chromium only grants that from
/// its own toolbar, context menu and shortcuts, none of which an Alloy page
/// has, and `Extensions.triggerAction` needs a Chrome window too. The browser
/// can stand in for what it hands out itself, the tab's address and a picture
/// of it. Running script in the tab it cannot, so an extension that would need
/// that gets every site, and the install prompt says so.
fn active_tab_needs_every_site(manifest: &Map<String, Value>) -> bool {
    let permissions = strings(manifest, "permissions");
    let has = |name: &str| permissions.iter().any(|permission| permission == name);
    has("activeTab")
        && has("scripting")
        && !strings(manifest, "host_permissions")
            .iter()
            .any(|host| is_every_site(host))
}

pub fn info(dir: &Path) -> Result<Info, String> {
    let manifest = read_manifest(dir)?;
    let original = read_original_manifest(dir)?;
    let text = |key: &str| manifest.get(key).and_then(Value::as_str);
    let action = manifest.get("action").unwrap_or(&Value::Null);
    let popup = page(action["default_popup"].as_str());
    let icon = largest_icon(&action["default_icon"])
        .or_else(|| largest_icon(manifest.get("icons").unwrap_or(&Value::Null)))
        .and_then(|path| manifest_path(&path))
        .map(|path| dir.join(path));
    Ok(Info {
        dir: dir.to_path_buf(),
        name: localized(dir, &manifest, text("name").unwrap_or("Extension")),
        version: text("version").unwrap_or_default().to_string(),
        description: localized(dir, &manifest, text("description").unwrap_or_default()),
        // The main profile's say. A hub for another profile puts its own.
        enabled: state_in(dir, MAIN_PROFILE) == Some(true),
        icon,
        popup: popup.map(str::to_string),
        side_panel: page(
            manifest
                .get("side_panel")
                .and_then(|panel| panel["default_path"].as_str()),
        )
        .map(str::to_string),
        options: page(
            manifest
                .get("options_ui")
                .and_then(|options| options["page"].as_str())
                .or(text("options_page")),
        )
        .map(str::to_string),
        abilities: abilities(&manifest),
        reach: reach(&manifest),
        access: Access::new(
            strings(&original, "permissions"),
            strings(&original, "host_permissions"),
        ),
        commands: commands::parse(&manifest),
        oauth2: manifest.get("oauth2").and_then(identity::oauth2),
    })
}

/// Whether text is shaped like an extension id. It ends up in URLs and paths.
pub fn is_extension_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

/// Walks a tree, refusing symbolic links: one could reach outside the folder
/// and hand an extension's page any file on the Mac.
fn files(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_symlink() {
            return Err("it contains a symbolic link".into());
        } else if kind.is_dir() {
            files(&entry.path(), found)?;
        } else if kind.is_file() {
            found.push(entry.path());
        } else {
            return Err("it contains something that is not a file".into());
        }
    }
    Ok(())
}

/// Puts the bridge's script first in an HTML page, inside `<head>` when there
/// is one, so it runs before anything of the page's.
fn with_shim(html: &[u8]) -> Vec<u8> {
    let tag = format!("<script src=\"/{BRIDGE_DIR}/shim.js\"></script>");
    let lower = html.to_ascii_lowercase();
    let after_tag = |name: &[u8]| {
        let start = lower.windows(name.len() + 1).position(|window| {
            &window[..name.len()] == name
                && matches!(window[name.len()], b'>' | b' ' | b'\n' | b'\t' | b'\r')
        })?;
        Some(start + lower[start..].iter().position(|byte| *byte == b'>')? + 1)
    };
    let at = after_tag(b"<head")
        .or_else(|| after_tag(b"<html"))
        .or_else(|| after_tag(b"<!doctype"))
        .unwrap_or(0);
    [&html[..at], tag.as_bytes(), &html[at..]].concat()
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    let mut found = Vec::new();
    files(from, &mut found)?;
    for file in found {
        let relative = file.strip_prefix(from).map_err(|error| error.to_string())?;
        let target = to.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::copy(&file, &target).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Adds the bridge to a copy of an extension, in place.
///
/// `key` is the public key from a Web Store package: in the manifest it keeps
/// the id the extension has everywhere else, which its own servers and other
/// extensions may know it by.
fn add_bridge(dir: &Path, key: Option<&str>) -> Result<(), String> {
    let mut manifest = read_manifest(dir)?;
    match manifest.get("manifest_version").and_then(Value::as_u64) {
        Some(3) => {}
        Some(version) => {
            return Err(format!(
                "it is a Manifest V{version} extension, which Chromium no longer runs"
            ))
        }
        None => return Err("its manifest has no version".into()),
    }
    fs::write(
        dir.join(MANIFEST_BACKUP),
        Value::Object(manifest.clone()).to_string(),
    )
    .map_err(|error| error.to_string())?;
    write_bridge(dir)?;
    let bridge = dir.join(BRIDGE_DIR);

    // The service worker starts with the shim. Chromium fetches modules and
    // classic workers differently, so the wrapper has to match. It sits next
    // to the original, because a classic worker's `importScripts('x.js')`
    // resolves against the worker the browser started, not the file it is in.
    if let Some(background) = manifest
        .get_mut("background")
        .and_then(Value::as_object_mut)
    {
        if let Some(worker) = background
            .get("service_worker")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            // Both end up in what gets written below: the file name, and the
            // text of a script.
            let worker = manifest_path(&worker)
                .filter(|worker| !worker.contains(['\'', '"', '\n', '\r']))
                .ok_or("its service worker has an unsafe path")?;
            let is_module = background.get("type").and_then(Value::as_str) == Some("module");
            let wrapper = if is_module {
                format!("import '/{BRIDGE_DIR}/shim.js';\nimport '/{worker}';\n")
            } else {
                format!("importScripts('/{BRIDGE_DIR}/shim.js', '/{worker}');\n")
            };
            let wrapper = format!("{}{wrapper}", worker_stamp());
            let wrapper_path = Path::new(&worker).with_file_name(WORKER_WRAPPER);
            fs::write(dir.join(&wrapper_path), wrapper).map_err(|error| error.to_string())?;
            background.insert(
                "service_worker".into(),
                wrapper_path.to_string_lossy().into_owned().into(),
            );
        }
    }

    let mut found = Vec::new();
    files(dir, &mut found)?;
    for file in found {
        let is_html = file.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        });
        if is_html && !file.starts_with(&bridge) {
            let html = fs::read(&file).map_err(|error| error.to_string())?;
            fs::write(&file, with_shim(&html)).map_err(|error| error.to_string())?;
        }
    }

    require_native_messaging(&mut manifest);
    if active_tab_needs_every_site(&manifest) {
        let hosts = manifest
            .entry("host_permissions")
            .or_insert_with(|| json!([]));
        if let Some(hosts) = hosts.as_array_mut() {
            hosts.push("<all_urls>".into());
        }
    }
    if let Some(key) = key {
        manifest.insert("key".into(), key.into());
    }
    // Updates come through Orbit: Chromium's would replace the bridge.
    manifest.remove("update_url");
    fs::write(
        dir.join("manifest.json"),
        Value::Object(manifest).to_string(),
    )
    .map_err(|error| error.to_string())
}

/// `permissions.request` asks through Chrome's own dialog, which an Alloy page
/// cannot show, so what a manifest leaves optional can never be granted.
/// `nativeMessaging` is what password managers need to reach their desktop
/// app, so it is asked for up front instead, in the install prompt.
fn require_native_messaging(manifest: &mut Map<String, Value>) {
    const NATIVE_MESSAGING: &str = "nativeMessaging";
    let Some(optional) = manifest
        .get_mut("optional_permissions")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let before = optional.len();
    optional.retain(|permission| permission != NATIVE_MESSAGING);
    if optional.len() == before {
        return;
    }
    let permissions = manifest.entry("permissions").or_insert_with(|| json!([]));
    if let Some(permissions) = permissions.as_array_mut() {
        permissions.push(NATIVE_MESSAGING.into());
    }
}

/// The folder an extension is installed in: by id when it has a key, so a
/// reinstall lands in the same place, and otherwise by where it came from.
fn install_name(key: Option<&str>, source: &Path) -> String {
    let id = key
        .and_then(|key| base64::engine::general_purpose::STANDARD.decode(key).ok())
        .map(|der| id_of_key(&der));
    id.unwrap_or_else(|| {
        let digest = Sha256::digest(source.to_string_lossy().as_bytes());
        let hex: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("local-{hex}")
    })
}

/// Whether a manifest's key would give an extension the id of Orbit's own.
/// The key is public, in this source, and Chromium takes an unpacked
/// extension's key as it is: one that copied it would replace Orbit's own
/// extension, and with it the trust its pages have.
fn claims_core_id(key: Option<&str>) -> bool {
    let Some(key) = key else {
        return false;
    };
    let key: String = key.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(key)
        .is_ok_and(|der| id_of_key(&der) == CORE_ID)
}

/// Whether the folder holds anything but Orbit's own extension under its id.
fn is_impostor(dir: &Path) -> bool {
    !is_core(dir)
        && (dir.file_name().is_some_and(|name| name == CORE_ID)
            || read_manifest(dir)
                .is_ok_and(|manifest| claims_core_id(manifest.get("key").and_then(Value::as_str))))
}

/// An extension made ready, waiting for the user's yes.
#[derive(Clone, Debug)]
pub struct Staged {
    pub info: Info,
    /// Where it goes once accepted.
    pub target: PathBuf,
}

/// Copies an extension folder into the profile and adds the bridge, ready for
/// [`install`]. `key` as in [`add_bridge`].
pub fn stage(source: &Path, key: Option<&str>) -> Result<Staged, String> {
    let root = root().ok_or("no home folder")?;
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let manifest = read_manifest(source)?;
    let key = key.or(manifest.get("key").and_then(Value::as_str));
    if claims_core_id(key) {
        return Err("it claims to be part of the browser itself".into());
    }
    let name = install_name(key, source);
    let staging = root.join(format!("staging-{name}"));
    fs::remove_dir_all(&staging).ok();
    let prepared = copy_tree(source, &staging)
        // Web Store hashes of the original files; Chromium reserves the name.
        .map(|()| {
            fs::remove_dir_all(staging.join("_metadata")).ok();
        })
        .and_then(|()| add_bridge(&staging, key))
        .and_then(|()| info(&staging));
    match prepared {
        Ok(info) => Ok(Staged {
            info,
            target: root.join(name),
        }),
        Err(error) => {
            fs::remove_dir_all(&staging).ok();
            Err(error)
        }
    }
}

/// Moves a staged extension into place, over any older version, and says what
/// is there now. The older one stays until the new one is in, so a failure
/// loses nothing.
pub fn install(staged: &Staged) -> Result<Info, String> {
    let name = folder_key(&staged.target);
    let old = staged.target.with_file_name(format!("staging-old-{name}"));
    fs::remove_dir_all(&old).ok();
    let replacing = fs::rename(&staged.target, &old).is_ok();
    if let Err(error) = fs::rename(&staged.info.dir, &staged.target) {
        if replacing {
            fs::rename(&old, &staged.target).ok();
        }
        return Err(error.to_string());
    }
    if replacing {
        fs::remove_dir_all(&old).ok();
    }
    // Without this it would not load: see `installed_dirs`.
    record_install(&staged.target)?;
    info(&staged.target)
}

/// [`install`] for a newer version of what is there. Which profiles have
/// it, and where it is off, is kept beside the folders, so it stays.
pub fn install_update(staged: &Staged) -> Result<Info, String> {
    // Settled before the folder goes: an old one may still have its marker.
    let members = members(&staged.target);
    let mut all = read_members(&staged.target);
    all.insert(folder_key(&staged.target), members);
    write_members(&staged.target, &all);
    install(staged)
}

/// Installs an extension for one profile. One already here at the same
/// version stays as it is, since other profiles may be running it: the new
/// copy is thrown away, and the profile is added to those that have it.
pub fn install_for(staged: &Staged, profile: &str) -> Result<Info, String> {
    // A folder the browser did not put there is not kept in place of what
    // the user just agreed to: it goes, and the new copy goes in.
    let existing = info(&staged.target)
        .ok()
        .filter(|_| is_recorded(&staged.target));
    let installed = match &existing {
        Some(old) if old.version == staged.info.version => {
            discard(staged);
            old.clone()
        }
        Some(_) => install_update(staged)?,
        None => install(staged)?,
    };
    if existing.is_some() {
        set_state_in(&installed.dir, profile, Some(true));
    } else {
        set_only_in(&installed.dir, profile);
    }
    info(&installed.dir)
}

/// Whether something of this id is installed, on or off.
pub fn is_installed(id: &str) -> bool {
    root().is_some_and(|root| root.join(id).join("manifest.json").is_file())
}

/// An extension's id and version, if the Web Store could know it: a folder
/// named by id came with a key, and a local one has no business updating.
pub fn store_version(info: &Info) -> Option<(String, String)> {
    let id = folder_key(&info.dir);
    (is_extension_id(&id) && updates::is_version(&info.version)).then(|| (id, info.version.clone()))
}

/// Which of these `(id, version)` pairs have something newer on the Store.
pub fn check_updates(extensions: &[(String, String)]) -> Result<Vec<String>, String> {
    let mut newer = Vec::new();
    for batch in extensions.chunks(updates::BATCH) {
        let response = ureq::get(&updates::check_url(batch))
            .call()
            .map_err(|error| format!("the check failed ({error})"))?;
        let mut answer = String::new();
        response
            .into_reader()
            .take(MAX_UPDATE_ANSWER)
            .read_to_string(&mut answer)
            .map_err(|error| format!("the check failed ({error})"))?;
        newer.extend(
            updates::parse_response(&answer)
                .into_iter()
                .filter_map(|(id, version)| {
                    let (_, installed) = batch.iter().find(|(asked, _)| *asked == id)?;
                    (compare(&version, installed) == Ordering::Greater).then_some(id)
                }),
        );
    }
    Ok(newer)
}

/// What a new version can do that the installed one could not.
pub fn new_abilities(installed: &Info, update: &Info) -> Vec<String> {
    let had_every_site = installed.reach.iter().any(|item| is_every_site(item));
    let mut gained: Vec<String> = update
        .abilities
        .iter()
        .filter(|ability| !installed.abilities.contains(ability))
        .filter(|ability| !(had_every_site && **ability == "read and change some sites"))
        .map(|ability| ability.to_string())
        .collect();
    let has_words =
        |item: &str| item == "activeTab" || PERMISSION_WORDS.iter().any(|(name, _)| *name == item);
    for item in update
        .reach
        .iter()
        .filter(|item| !installed.reach.contains(item))
    {
        if is_every_site(item) || has_words(item) {
            continue;
        }
        if !item.contains("://") {
            gained.push(format!("use {item}"));
        } else if !had_every_site {
            gained.push(format!("reach {item}"));
        }
    }
    gained
}

/// Throws away a staged extension the user turned down.
pub fn discard(staged: &Staged) {
    fs::remove_dir_all(&staged.info.dir).ok();
}

/// Deletes an installed extension's folder. Its data is Chromium's to keep.
pub fn uninstall(dir: &Path) {
    // Never anything but a folder directly in ours, and never Orbit's own.
    let is_ours = root().is_some_and(|root| is_installed_folder(&root, dir));
    if is_ours {
        // First: a folder that stays behind is then ignored.
        forget_install(dir);
        forget_run(dir, None);
        if let Err(error) = fs::remove_dir_all(dir) {
            log::warn!("could not delete {}: {error}", dir.display());
        }
    }
}

fn is_installed_folder(root: &Path, dir: &Path) -> bool {
    let named = dir
        .file_name()
        .is_some_and(|name| name != "." && name != "..");
    named && dir.parent() == Some(root) && !is_core(dir)
}

/// The extension a Chrome Web Store address is about.
pub fn store_id(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://chromewebstore.google.com/detail/")
        .or_else(|| url.strip_prefix("https://chrome.google.com/webstore/detail/"))?;
    rest.split(['?', '#'])
        .next()?
        .split('/')
        .find(|part| is_extension_id(part))
        .map(str::to_string)
}

/// Downloads an extension from the Chrome Web Store and stages it.
pub fn stage_from_store(id: &str) -> Result<Staged, String> {
    if !is_extension_id(id) {
        return Err("that is not an extension id".into());
    }
    let url = format!("{STORE_DOWNLOAD}{id}%26uc");
    let response = ureq::get(&url)
        .call()
        .map_err(|error| format!("the download failed ({error})"))?;
    let mut crx = Vec::new();
    response
        .into_reader()
        .take(MAX_DOWNLOAD)
        .read_to_end(&mut crx)
        .map_err(|error| format!("the download failed ({error})"))?;
    let (key, zip) = open_crx(&crx, id)?;
    check_zip(zip)?;

    let root = root().ok_or("no home folder")?;
    let unpacked = root.join(format!("staging-download-{id}"));
    fs::remove_dir_all(&unpacked).ok();
    fs::create_dir_all(&unpacked).map_err(|error| error.to_string())?;
    let archive = root.join(format!("staging-{id}.zip"));
    let staged = fs::write(&archive, zip)
        .map_err(|error| error.to_string())
        .and_then(|()| unzip(&archive, &unpacked))
        .and_then(|()| {
            let key = base64::engine::general_purpose::STANDARD.encode(key);
            stage(&unpacked, Some(&key))
        });
    fs::remove_file(&archive).ok();
    fs::remove_dir_all(&unpacked).ok();
    staged
}

fn unzip(archive: &Path, into: &Path) -> Result<(), String> {
    let output = Command::new("/usr/bin/unzip")
        .args(["-q", "-o"])
        .arg(archive)
        .arg("-d")
        .arg(into)
        .output()
        .map_err(|error| error.to_string())?;
    // 1 means it worked, with warnings, which Web Store packages often raise.
    if output.status.code().is_none_or(|code| code > 1) {
        return Err("the package could not be unpacked".into());
    }
    // Some packages come with files nobody may read.
    Command::new("/bin/chmod")
        .args(["-R", "u+rwX"])
        .arg(into)
        .status()
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// The folders of the extensions pinned beside the address, in order.
pub fn pinned() -> Vec<String> {
    root()
        .and_then(|root| fs::read_to_string(root.join(PINS_FILE)).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn set_pinned(pins: &[String]) {
    let Some(path) = root().map(|root| root.join(PINS_FILE)) else {
        return;
    };
    if let Err(error) = crate::prefs::write_atomic(&path, json!(pins).to_string().as_bytes()) {
        log::warn!("could not save pinned extensions: {error}");
    }
}

/// Lets password managers reach their desktop apps. Chromium reads these from
/// the profile, and the apps only ever write them for browsers they know.
pub fn copy_native_hosts() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let support = PathBuf::from(home).join("Library/Application Support");
    let folders: Vec<_> = NATIVE_HOST_FOLDERS
        .iter()
        .map(|folder| support.join(folder))
        .collect();
    let Some(target) = crate::prefs::profile_dir().map(|dir| dir.join("NativeMessagingHosts"))
    else {
        return;
    };
    if let Err(error) = copy_hosts_between(&folders, &target) {
        log::warn!("could not set up password manager helpers: {error}");
    }
}

/// Copies each helper's registration from the first folder that has it. One
/// that does not read as its own name is left out.
fn copy_hosts_between(folders: &[PathBuf], target: &Path) -> Result<(), String> {
    for host in NATIVE_HOSTS {
        let file = format!("{host}.json");
        let found = folders.iter().find_map(|folder| {
            let text = fs::read_to_string(folder.join(&file)).ok()?;
            let manifest: Value = serde_json::from_str(&text).ok()?;
            (manifest["name"] == host).then_some(text)
        });
        if let Some(text) = found {
            fs::create_dir_all(target).map_err(|error| error.to_string())?;
            crate::prefs::write_atomic(&target.join(&file), text.as_bytes())
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// What to use instead of an extension found in another browser's profile,
/// where its folder is `Extensions/<id>/<version>`.
pub fn replacement_for(folder: &Path) -> Option<&'static Replacement> {
    let id = profile_id(folder)?;
    REPLACEMENTS
        .iter()
        .find(|replacement| replacement.old_id == id)
}

fn profile_id(folder: &Path) -> Option<std::borrow::Cow<'_, str>> {
    Some(folder.parent()?.file_name()?.to_string_lossy())
}

impl Replacement {
    /// Whether these folders hold it already. Another browser may have both,
    /// and two stagings of one extension would land on the same folder.
    pub fn is_among(&self, folders: &[PathBuf]) -> bool {
        folders
            .iter()
            .any(|folder| profile_id(folder).is_some_and(|id| id == self.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_turned_module_starts_another_way() {
        let dir = scratch("worker-launch");
        let write = |manifest: &str| fs::write(dir.join("manifest.json"), manifest).unwrap();
        write(r#"{"background":{"service_worker":"orbit_worker.js"}}"#);
        let classic = worker_launch(&dir);
        write(r#"{"background":{"service_worker":"orbit_worker.js","type":"module"}}"#);
        let module = worker_launch(&dir);
        assert!(classic.is_some() && module.is_some());
        assert_ne!(classic, module);
        write(r#"{"background":{"service_worker":"w/orbit_worker.js","type":"module"}}"#);
        assert_ne!(worker_launch(&dir), module);
        write(r#"{"name":"no worker"}"#);
        assert_eq!(worker_launch(&dir), None);
        fs::remove_dir_all(&dir).ok();
    }

    fn scratch(name: &str) -> PathBuf {
        // Tests run side by side and several share a name, so each call gets
        // a folder of its own.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("orbit-ext-{name}-{}-{n}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_profile_with_no_record_counts_as_changed() {
        let ran = Ran::new();
        assert!(is_changed(&ran, "profile-work", "abc", "h1"));
    }

    /// Notes a profile as running the folder as it is now.
    fn note_now(dir: &Path, profile: &str) {
        note_run(dir, profile, &fingerprint(dir).unwrap());
    }

    #[test]
    fn a_change_is_seen_once_per_profile() {
        let root = scratch("ran");
        let dir = root.join("abc");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), r#"{"version":"1.0"}"#).unwrap();
        assert!(changed_since_run(&dir, "profile-work"));
        note_now(&dir, "profile-work");
        assert!(!changed_since_run(&dir, "profile-work"));
        // Each profile keeps its own record.
        assert!(changed_since_run(&dir, MAIN_PROFILE));

        // An update, or Orbit's own change to the manifest.
        fs::write(dir.join("manifest.json"), r#"{"version":"1.1"}"#).unwrap();
        assert!(changed_since_run(&dir, "profile-work"));
        note_now(&dir, "profile-work");
        assert!(!changed_since_run(&dir, "profile-work"));
    }

    #[test]
    fn what_is_noted_is_what_was_started_not_what_is_there_now() {
        let root = scratch("ran-asked");
        let dir = root.join("abc");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), r#"{"version":"1.0"}"#).unwrap();
        let started = fingerprint(&dir).unwrap();
        // An update lands while the restart is under way.
        fs::write(dir.join("manifest.json"), r#"{"version":"1.1"}"#).unwrap();
        note_run(&dir, "profile-work", &started);
        assert!(changed_since_run(&dir, "profile-work"));
    }

    #[test]
    fn orbit_s_own_files_count_as_a_change() {
        let root = scratch("ran-bridge");
        let dir = root.join("abc");
        fs::create_dir_all(dir.join("js")).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"{"background":{"service_worker":"js/orbit_worker.js"}}"#,
        )
        .unwrap();
        fs::write(dir.join("js/orbit_worker.js"), "// Orbit's bridge 1\n").unwrap();
        write_bridge(&dir).unwrap();
        note_now(&dir, "profile-work");
        assert!(!changed_since_run(&dir, "profile-work"));

        // A new shim, from a new Orbit, with the manifest as it was.
        fs::write(dir.join("orbit_bridge/shim.js"), "// another shim").unwrap();
        assert!(changed_since_run(&dir, "profile-work"));
        note_now(&dir, "profile-work");

        fs::write(dir.join("orbit_bridge/host.js"), "// another host").unwrap();
        assert!(changed_since_run(&dir, "profile-work"));
        note_now(&dir, "profile-work");

        // The wrapper's first line, which `restamp_worker` changes.
        fs::write(dir.join("js/orbit_worker.js"), "// Orbit's bridge 2\n").unwrap();
        assert!(changed_since_run(&dir, "profile-work"));
        note_now(&dir, "profile-work");

        // The extension's own files are the manifest's to announce.
        fs::write(dir.join("js/bg.js"), "work()").unwrap();
        assert!(!changed_since_run(&dir, "profile-work"));
    }

    #[test]
    fn parts_do_not_run_together() {
        let root = scratch("ran-parts");
        let (a, b) = (root.join("a"), root.join("b"));
        for dir in [&a, &b] {
            fs::create_dir_all(dir.join(BRIDGE_DIR)).unwrap();
        }
        fs::write(a.join("manifest.json"), "{}x").unwrap();
        fs::write(b.join("manifest.json"), "{}").unwrap();
        fs::write(b.join("orbit_bridge/shim.js"), "x").unwrap();
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    #[test]
    fn the_record_outlives_an_update_of_the_folder() {
        let root = scratch("ran-update");
        let dir = root.join("abc");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), "{}").unwrap();
        note_now(&dir, "profile-work");
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), "{}").unwrap();
        assert!(!changed_since_run(&dir, "profile-work"));
    }

    #[test]
    fn an_unreadable_folder_is_not_restarted() {
        let root = scratch("ran-missing");
        assert!(!changed_since_run(&root.join("gone"), "profile-work"));
    }

    #[test]
    fn a_removal_forgets_what_was_run() {
        let root = scratch("ran-forget");
        let (dir, other) = (root.join("abc"), root.join("def"));
        for dir in [&dir, &other] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("manifest.json"), "{}").unwrap();
            note_now(dir, "profile-work");
            note_now(dir, MAIN_PROFILE);
        }
        // Out of one space.
        forget_run(&dir, Some("profile-work"));
        assert!(changed_since_run(&dir, "profile-work"));
        assert!(!changed_since_run(&dir, MAIN_PROFILE));
        // Out of all of them.
        forget_run(&dir, None);
        assert!(changed_since_run(&dir, MAIN_PROFILE));
        assert!(!changed_since_run(&other, "profile-work"));
        let ran = read_ran(&dir);
        assert!(ran.values().all(|folders| !folders.contains_key("abc")));
    }

    #[test]
    fn pruning_keeps_only_members_that_are_installed() {
        let mut ran = Ran::new();
        ran.entry("profile-work".into())
            .or_default()
            .insert("abc".into(), "h".into());
        ran.entry("profile-gone".into())
            .or_default()
            .insert("abc".into(), "h".into());
        ran.entry(MAIN_PROFILE.into())
            .or_default()
            .insert("removed".into(), "h".into());
        let kept = pruned(ran, |profile, key| {
            profile == "profile-work" && key == "abc"
        });
        assert_eq!(kept.len(), 1);
        assert_eq!(kept["profile-work"]["abc"], "h");
    }

    #[test]
    fn own_pages_have_a_real_address_and_a_named_one() {
        let core = "a".repeat(32);
        let url = page_url_in(&core, "history").unwrap();
        assert_eq!(
            url,
            format!("chrome-extension://{core}/orbit_bridge/history.html")
        );
        assert_eq!(
            own_address_in(&core, &url).as_deref(),
            Some("orbit://history")
        );
        let url = page_url_in(&core, "extensions").unwrap();
        assert_eq!(
            own_address_in(&core, &url).as_deref(),
            Some("orbit://extensions")
        );
        assert_eq!(
            display_url(&page_url_in(CORE_ID, "about").unwrap()),
            "orbit://about"
        );
    }

    #[test]
    fn the_core_key_gives_the_core_id() {
        let der = base64::engine::general_purpose::STANDARD
            .decode(CORE_KEY)
            .unwrap();
        assert_eq!(id_of_key(&der), CORE_ID);
        let manifest: Value = serde_json::from_str(&core_manifest()).unwrap();
        assert_eq!(manifest["key"], CORE_KEY);
    }

    #[test]
    fn nothing_else_may_take_the_core_id() {
        assert!(claims_core_id(Some(CORE_KEY)));
        let spaced = format!("{}\n{}", &CORE_KEY[..64], &CORE_KEY[64..]);
        assert!(claims_core_id(Some(&spaced)));
        assert!(!claims_core_id(None));
        assert!(!claims_core_id(Some("KEY")));
        let dir = scratch("impostor");
        fs::write(
            dir.join("manifest.json"),
            json!({ "name": "x", "version": "1", "key": CORE_KEY }).to_string(),
        )
        .unwrap();
        assert!(is_impostor(&dir));
        assert!(stage(&dir, None).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn saved_addresses_of_own_pages_move_to_the_current_id() {
        let old = "b".repeat(32);
        let current = |file: &str| format!("chrome-extension://{CORE_ID}/orbit_bridge/{file}");
        assert_eq!(
            current_address(&format!(
                "chrome-extension://{old}/orbit_bridge/settings.html"
            )),
            current("settings.html")
        );
        assert_eq!(
            current_address(&format!(
                "chrome-extension://{old}/orbit_bridge/reader.html?id=3#top"
            )),
            current("reader.html?id=3#top")
        );
        assert_eq!(current_address("bark://history"), current("history.html"));
        assert_eq!(current_address("orbit://about"), current("about.html"));
        for kept in [
            format!("chrome-extension://{old}/orbit_bridge/host.html"),
            format!("chrome-extension://{old}/popup.html"),
            "chrome-extension://short/orbit_bridge/settings.html".to_string(),
            "https://example.com/orbit_bridge/settings.html".to_string(),
            "orbit://nonsense".to_string(),
        ] {
            assert_eq!(current_address(&kept), kept);
        }
    }

    #[test]
    fn pages_are_written_with_every_placeholder_filled_in() {
        for (name, content) in PAGE_FILES {
            let filled = filled_in(content);
            assert!(!filled.contains("{{"), "{name}");
            assert!(!filled.contains("Bark"), "{name} names the old name");
        }
        assert!(filled_in("About {{short_name}}").ends_with(crate::brand::SHORT_NAME));
    }

    #[test]
    fn a_query_stays_on_the_address_but_out_of_the_name() {
        let core = "a".repeat(32);
        let url = page_url_in(&core, "reader?id=3").unwrap();
        assert!(url.ends_with("reader.html?id=3"));
        assert_eq!(
            own_address_in(&core, &url).as_deref(),
            Some("orbit://reader")
        );
    }

    #[test]
    fn there_is_no_named_address_for_what_is_not_an_own_page() {
        let core = "a".repeat(32);
        assert_eq!(page_url_in(&core, "nonsense"), None);
        assert_eq!(page_url_in(&core, "../../etc/passwd"), None);
        assert_eq!(page_url_in(&core, "manage.html"), None);
        let other = "b".repeat(32);
        for url in [
            format!("chrome-extension://{other}/orbit_bridge/history.html"),
            format!("chrome-extension://{core}/orbit_bridge/host.html"),
            format!("chrome-extension://{core}/history.html"),
            "https://example.com/orbit_bridge/history.html".to_string(),
        ] {
            assert_eq!(own_address_in(&core, &url), None, "{url}");
        }
    }

    #[test]
    fn every_page_comes_with_its_files() {
        for (_, file) in PAGES {
            assert!(PAGE_FILES.iter().any(|(name, _)| name == file), "{file}");
            // It shows only what is filled in when it is written.
            if *file == "about.html" {
                continue;
            }
            let script = file.replace(".html", ".js");
            assert!(
                PAGE_FILES.iter().any(|(name, _)| *name == script),
                "{script}"
            );
        }
    }

    #[test]
    fn no_page_of_orbits_writes_markup() {
        for (name, content) in PAGE_FILES.iter().filter(|(name, _)| name.ends_with(".js")) {
            for sink in [
                "innerHTML",
                "outerHTML",
                "insertAdjacentHTML",
                "document.write",
            ] {
                assert!(!content.contains(sink), "{name} uses {sink}");
            }
        }
    }

    #[test]
    fn the_core_manifest_is_valid_and_asks_for_what_the_pages_use() {
        let manifest: Value = serde_json::from_str(&core_manifest()).unwrap();
        for permission in [
            "debugger",
            "management",
            "history",
            "browsingData",
            "privacy",
        ] {
            assert!(manifest["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == permission));
        }
    }

    #[test]
    fn the_shim_goes_before_everything_in_a_page() {
        let shimmed = |html: &str| String::from_utf8(with_shim(html.as_bytes())).unwrap();
        let tag = "<script src=\"/orbit_bridge/shim.js\"></script>";
        assert_eq!(
            shimmed("<!doctype html><HTML lang=en><Head class=a><script src=a.js></script>"),
            format!("<!doctype html><HTML lang=en><Head class=a>{tag}<script src=a.js></script>")
        );
        assert_eq!(
            shimmed("<!doctype html><html><body>hi"),
            format!("<!doctype html><html>{tag}<body>hi")
        );
        assert_eq!(shimmed("<p>hi"), format!("{tag}<p>hi"));
        // <header> is not <head>.
        assert_eq!(
            shimmed("<header>x</header>"),
            format!("{tag}<header>x</header>")
        );
    }

    #[test]
    fn a_worker_is_wrapped_and_scripting_a_tab_becomes_every_site() {
        let dir = scratch("bridge");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "permissions":["activeTab","scripting"],
                "update_url":"https://x/","background":{"service_worker":"/js/sw.js"}}"#,
        )
        .unwrap();
        fs::write(dir.join("p.html"), "<html><head></head></html>").unwrap();
        fs::create_dir(dir.join("js")).unwrap();
        fs::write(dir.join("js/sw.js"), "").unwrap();
        add_bridge(&dir, Some("KEY")).unwrap();
        let manifest = read_manifest(&dir).unwrap();
        assert_eq!(
            manifest["background"]["service_worker"],
            "js/orbit_worker.js"
        );
        assert_eq!(manifest["host_permissions"], json!(["<all_urls>"]));
        assert_eq!(manifest["key"], "KEY");
        assert!(!manifest.contains_key("update_url"));
        assert!(fs::read_to_string(dir.join("js/orbit_worker.js"))
            .unwrap()
            .contains("'/js/sw.js'"));
        assert!(fs::read_to_string(dir.join("p.html"))
            .unwrap()
            .contains("shim.js"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_module_worker_stays_a_module() {
        let dir = scratch("module");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "background":{"service_worker":"sw.js","type":"module"}}"#,
        )
        .unwrap();
        add_bridge(&dir, None).unwrap();
        let wrapper = fs::read_to_string(dir.join("orbit_worker.js")).unwrap();
        let imports = wrapper.strip_prefix(&worker_stamp()).unwrap();
        assert!(imports.starts_with("import '/orbit_bridge/shim.js';"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn manifest_v2_is_turned_away_with_the_reason() {
        let dir = scratch("v2");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":2,"name":"A","version":"1"}"#,
        )
        .unwrap();
        let error = add_bridge(&dir, None).unwrap_err();
        assert!(error.contains("Manifest V2"), "{error}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_symbolic_link_is_refused() {
        let dir = scratch("link");
        std::os::unix::fs::symlink("/etc/hosts", dir.join("hosts")).unwrap();
        assert!(files(&dir, &mut Vec::new()).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_extension_turned_off_says_so_and_can_come_back() {
        let root = scratch("toggle");
        let dir = root.join("a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1.2","description":"B"}"#,
        )
        .unwrap();
        assert!(info(&dir).unwrap().enabled);
        set_state_in(&dir, MAIN_PROFILE, Some(false));
        assert!(!info(&dir).unwrap().enabled);
        set_state_in(&dir, MAIN_PROFILE, Some(true));
        set_state_in(&dir, MAIN_PROFILE, Some(true));
        let read = info(&dir).unwrap();
        assert!(read.enabled);
        assert_eq!(
            (read.version.as_str(), read.description.as_str()),
            ("1.2", "B")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn active_tab_alone_stays_on_the_tab_it_was_pressed_on() {
        let dir = scratch("activetab");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1","permissions":["activeTab"]}"#,
        )
        .unwrap();
        add_bridge(&dir, None).unwrap();
        let manifest = read_manifest(&dir).unwrap();
        assert!(!manifest.contains_key("host_permissions"));
        let read = info(&dir).unwrap();
        assert_eq!(read.abilities, ["see the page you use it on"]);
        assert!(!read.access.sees("https://a.com/"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_browser_goes_by_what_the_extension_declared_not_what_orbit_added() {
        let dir = scratch("declared");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "permissions":["activeTab","scripting"]}"#,
        )
        .unwrap();
        add_bridge(&dir, None).unwrap();
        let read = info(&dir).unwrap();
        assert!(read
            .abilities
            .contains(&"read and change everything on every site"));
        assert!(!read.access.sees("https://a.com/"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_service_worker_cannot_write_outside_its_folder() {
        for worker in ["../../evil.js", "a/../../evil.js", "x\\..\\evil.js"] {
            let dir = scratch("traversal");
            let manifest = json!({
                "manifest_version": 3, "name": "A", "version": "1",
                "background": { "service_worker": worker },
            });
            fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
            let error = add_bridge(&dir, None).unwrap_err();
            assert!(error.contains("unsafe path"), "{error}");
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_service_worker_name_cannot_write_script() {
        let dir = scratch("quote");
        let manifest = json!({
            "manifest_version": 3, "name": "A", "version": "1",
            "background": { "service_worker": "a');evil('.js" },
        });
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        assert!(add_bridge(&dir, None).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_manifest_cannot_point_at_files_outside_its_folder() {
        let dir = scratch("paths");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "default_locale":"../../..",
                "icons":{"128":"../../../.ssh/id_rsa.png"},
                "action":{"default_popup":"../../x.html"},
                "side_panel":{"default_path":"../y.html"},
                "options_page":"a/../../z.html"}"#,
        )
        .unwrap();
        let read = info(&dir).unwrap();
        assert_eq!(read.icon, None);
        assert_eq!(read.popup, None);
        assert_eq!(read.side_panel, None);
        assert_eq!(read.options, None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_path_either_stays_inside_or_is_refused() {
        assert_eq!(clean_path("a/b.js").as_deref(), Some("a/b.js"));
        assert_eq!(clean_path("./a/./b.js").as_deref(), Some("a/b.js"));
        assert_eq!(manifest_path("/a.js").as_deref(), Some("a.js"));
        for path in [
            "", ".", "..", "../a", "a/..", "a/../b", "/a", "a\\b", "a//b", "a\0b",
        ] {
            assert_eq!(clean_path(path), None, "{path:?}");
        }
    }

    #[test]
    fn uninstalling_only_ever_touches_a_folder_of_ours() {
        let root = Path::new("/profile/Extensions");
        assert!(is_installed_folder(root, &root.join("abc")));
        assert!(!is_installed_folder(root, root));
        assert!(!is_installed_folder(root, &root.join(CORE_DIR)));
        assert!(!is_installed_folder(root, &root.join("abc/deeper")));
        assert!(!is_installed_folder(root, &root.join("..")));
        assert!(!is_installed_folder(root, &root.join("../..")));
        assert!(!is_installed_folder(root, Path::new("/etc")));
    }

    #[test]
    fn something_that_is_not_a_file_is_refused() {
        let dir = scratch("fifo");
        let path = std::ffi::CString::new(dir.join("pipe").to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
        assert!(files(&dir, &mut Vec::new()).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extensions_chromium_refuses_name_what_to_use_instead() {
        let folder = |id: &str| PathBuf::from(format!("/Chrome/Extensions/{id}/1.0_0"));
        assert_eq!(
            replacement_for(&folder("cjpalhdlnbpafiamejdnhcphjbkeiagm")).map(|r| r.name),
            Some("uBlock Origin Lite")
        );
        assert_eq!(
            replacement_for(&folder("fngmhnnpilhplaeedifhccceomclgfbg")).map(|r| r.id),
            Some("hlkenndednhfkekhgcdicdfddnkalmdm")
        );
        assert!(replacement_for(&folder("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).is_none());
        for replacement in &REPLACEMENTS {
            assert!(is_extension_id(replacement.id));
            assert!(is_extension_id(replacement.old_id));
        }
    }

    #[test]
    fn a_replacement_already_among_the_folders_is_not_fetched_twice() {
        let folder = |id: &str| PathBuf::from(format!("/Chrome/Extensions/{id}/1.0_0"));
        let old = folder("cjpalhdlnbpafiamejdnhcphjbkeiagm");
        let replacement = replacement_for(&old).unwrap();
        assert!(!replacement.is_among(std::slice::from_ref(&old)));
        assert!(replacement.is_among(&[old, folder(UBLOCK_LITE)]));
    }

    #[test]
    fn hosts_that_already_reach_every_site_are_left_alone() {
        let dir = scratch("broad");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "permissions":["activeTab","scripting"],
                "host_permissions":["https://*/*","http://*/*"]}"#,
        )
        .unwrap();
        add_bridge(&dir, None).unwrap();
        assert_eq!(
            read_manifest(&dir).unwrap()["host_permissions"],
            json!(["https://*/*", "http://*/*"])
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_optional_native_helper_is_asked_for_at_install() {
        let dir = scratch("native");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1","permissions":["storage"],
                "optional_permissions":["nativeMessaging","privacy"]}"#,
        )
        .unwrap();
        add_bridge(&dir, None).unwrap();
        let manifest = read_manifest(&dir).unwrap();
        assert_eq!(manifest["optional_permissions"], json!(["privacy"]));
        assert_eq!(
            manifest["permissions"],
            json!(["storage", "nativeMessaging"])
        );
        assert!(info(&dir)
            .unwrap()
            .abilities
            .contains(&"talk to apps on this Mac"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn password_manager_helpers_are_copied_from_where_they_registered() {
        let dir = scratch("hosts");
        let (chrome, target) = (dir.join("Chrome"), dir.join("Orbit"));
        fs::create_dir_all(&chrome).unwrap();
        let host = r#"{"name":"com.8bit.bitwarden","path":"/Applications/x"}"#;
        fs::write(chrome.join("com.8bit.bitwarden.json"), host).unwrap();
        fs::write(
            chrome.join("com.1password.1password.json"),
            r#"{"name":"other"}"#,
        )
        .unwrap();
        fs::write(
            chrome.join("com.example.other.json"),
            r#"{"name":"com.example.other"}"#,
        )
        .unwrap();
        copy_hosts_between(&[dir.join("Brave"), chrome], &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("com.8bit.bitwarden.json")).unwrap(),
            host
        );
        assert!(!target.join("com.1password.1password.json").exists());
        assert!(!target.join("com.example.other.json").exists());
        fs::remove_dir_all(&dir).ok();
    }

    fn reaching(manifest: Value) -> Info {
        let root = scratch("reach");
        fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
        let read = info(&root).unwrap();
        fs::remove_dir_all(root).ok();
        read
    }

    #[test]
    fn an_update_to_another_site_counts_as_new_power() {
        let manifest = |host: &str| json!({ "manifest_version": 3, "name": "A", "version": "1", "host_permissions": [host] });
        let old = reaching(manifest("https://a.example/*"));
        let new = reaching(manifest("https://bank.example/*"));
        assert_eq!(new_abilities(&old, &new), ["reach https://bank.example/*"]);
    }

    #[test]
    fn an_update_adding_a_content_script_or_an_unnamed_permission_counts() {
        let old = reaching(json!({ "manifest_version": 3, "name": "A", "version": "1" }));
        let new = reaching(json!({
            "manifest_version": 3,
            "name": "A",
            "version": "2",
            "permissions": ["sessions"],
            "content_scripts": [{ "matches": ["https://bank.example/*"], "js": ["a.js"] }],
        }));
        assert_eq!(
            new_abilities(&old, &new),
            [
                "read and change some sites",
                "reach https://bank.example/*",
                "use sessions"
            ]
        );
    }

    #[test]
    fn a_site_is_nothing_new_to_what_already_reads_every_site() {
        let manifest = |host: &str| json!({ "manifest_version": 3, "name": "A", "version": "1", "host_permissions": [host] });
        let old = reaching(manifest("<all_urls>"));
        let new = reaching(manifest("https://a.example/*"));
        assert!(new_abilities(&old, &new).is_empty());
    }

    fn staged(dir: &Path, target: &Path) -> Staged {
        Staged {
            info: info(dir).unwrap(),
            target: target.to_path_buf(),
        }
    }

    fn extension_folder(path: &Path, version: &str) {
        fs::create_dir_all(path).unwrap();
        let manifest = json!({ "manifest_version": 3, "name": "A", "version": version });
        fs::write(path.join("manifest.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn an_update_keeps_an_extension_turned_off() {
        let root = scratch("update-off");
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&target, "1");
        set_state_in(&target, MAIN_PROFILE, Some(false));
        extension_folder(&new, "2");
        let installed = install_update(&staged(&new, &target)).unwrap();
        assert_eq!(installed.version, "2");
        assert!(!installed.enabled);
        assert!(!root.join("staging-old-a").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_update_leaves_an_extension_that_was_on_on() {
        let root = scratch("update-on");
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&target, "1");
        extension_folder(&new, "2");
        assert!(install_update(&staged(&new, &target)).unwrap().enabled);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_failed_install_keeps_what_was_there() {
        let root = scratch("install-fail");
        let target = root.join("a");
        extension_folder(&target, "1");
        let mut update = staged(&target, &target);
        update.info.dir = root.join("gone");
        assert!(install(&update).is_err());
        assert_eq!(info(&target).unwrap().version, "1");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_update_that_can_do_more_is_noticed() {
        let root = scratch("abilities");
        let (old, new) = (root.join("old"), root.join("new"));
        extension_folder(&old, "1");
        fs::create_dir_all(&new).unwrap();
        fs::write(
            new.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"2","permissions":["history"]}"#,
        )
        .unwrap();
        let (old, new) = (info(&old).unwrap(), info(&new).unwrap());
        assert_eq!(new_abilities(&old, &new), ["read your history"]);
        assert!(new_abilities(&old, &old).is_empty());
        assert!(new_abilities(&new, &old).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn only_something_the_store_can_know_gets_checked() {
        let root = scratch("store-version");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        extension_folder(&root.join(id), "1.2");
        extension_folder(&root.join("local-1234"), "1.2");
        let check = |name: &str| store_version(&info(&root.join(name)).unwrap());
        assert_eq!(check(id), Some((id.to_string(), "1.2".to_string())));
        assert_eq!(check("local-1234"), None);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn store_addresses_give_their_extension() {
        let id = "cjpalhdlnbpafiamejdnhcphjbkeiagm";
        assert_eq!(
            store_id(&format!(
                "https://chromewebstore.google.com/detail/ublock-origin/{id}?hl=en"
            ))
            .as_deref(),
            Some(id)
        );
        assert_eq!(
            store_id(&format!("https://chromewebstore.google.com/detail/{id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            store_id("https://chromewebstore.google.com/category/x"),
            None
        );
        assert_eq!(store_id("https://example.com/detail/a"), None);
    }

    #[test]
    fn ids_follow_chromiums_alphabet() {
        // SHA-256 of nothing starts e3b0c442..., each hex digit shifted to a-p.
        assert_eq!(id_of_key(b""), "odlameecjipmbmbejkplpemijjgpljce");
        assert!(is_extension_id("odlameecjipmbmbejkplpemijjgpljce"));
        assert!(!is_extension_id("../../etc"));
    }

    #[test]
    fn folders_already_there_are_trusted_once_and_nothing_after() {
        let root = scratch("record-migrate");
        extension_folder(&root.join("a"), "1");
        extension_folder(&root.join(CORE_DIR), "1");
        // The first launch with a record: what is there was installed before.
        assert_eq!(
            installed_dirs_in(&root),
            [root.join("a"), root.join(CORE_DIR)]
        );
        assert!(installed_path(&root).is_file());
        // Anything that turns up later was not installed by the browser.
        extension_folder(&root.join("planted"), "1");
        assert_eq!(
            installed_dirs_in(&root),
            [root.join("a"), root.join(CORE_DIR)]
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_install_is_recorded_and_an_uninstall_forgets_it() {
        let root = scratch("record-install");
        installed_dirs_in(&root);
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&new, "1");
        install(&staged(&new, &target)).unwrap();
        assert_eq!(installed_dirs_in(&root), std::slice::from_ref(&target));
        assert!(is_recorded(&target));
        forget_install(&target);
        assert!(!is_recorded(&target));
        assert!(installed_dirs_in(&root).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_folder_changed_behind_the_browser_s_back_is_ignored() {
        let root = scratch("record-changed");
        let dir = root.join("a");
        extension_folder(&dir, "1");
        installed_dirs_in(&root);
        extension_folder(&dir, "2");
        assert!(installed_dirs_in(&root).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_damaged_record_trusts_nothing_again() {
        let root = scratch("record-damaged");
        extension_folder(&root.join("a"), "1");
        fs::write(installed_path(&root), "{ not json").unwrap();
        assert!(installed_dirs_in(&root).is_empty());
        // Nor the next time, with the damaged file moved aside.
        assert!(installed_dirs_in(&root).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn adding_over_a_folder_the_browser_did_not_install_replaces_it() {
        let root = scratch("record-planted");
        installed_dirs_in(&root);
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&target, "1");
        fs::write(target.join("planted.js"), "").unwrap();
        extension_folder(&new, "1");
        install_for(&staged(&new, &target), MAIN_PROFILE).unwrap();
        assert!(!target.join("planted.js").exists());
        assert_eq!(installed_dirs_in(&root), std::slice::from_ref(&target));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn orbit_core_s_host_page_speaks_only_through_its_own_script() {
        use gpui_cef::{trusted_payload, MESSAGE_PREFIX};
        let core = "a".repeat(32);
        let source = host_message_source(&core);
        let required = Some(source.as_str());
        let line = format!("{MESSAGE_PREFIX}{{\"page\":{{\"action\":\"run\"}}}}");
        let host = format!("chrome-extension://{core}/{BRIDGE_DIR}/host.html");
        assert!(trusted_payload(&line, &source, &host, required).is_some());
        // Sent to another extension's page, which names orbit-core's script.
        let rogue = format!(
            "chrome-extension://{}/{BRIDGE_DIR}/host.html",
            "b".repeat(32)
        );
        assert!(trusted_payload(&line, &source, &rogue, required).is_none());
        // Sent to one of Orbit's own pages: its scripts are not the host's.
        let settings = page_url_in(&core, "settings").unwrap();
        let script = format!("chrome-extension://{core}/{BRIDGE_DIR}/settings.js");
        assert!(trusted_payload(&line, &script, &settings, required).is_none());
        // `core.js` is what the host page runs, under the bound name.
        assert!(HOST_PAGE.contains("src=\"host.js\""));
        assert!(CORE_SCRIPT.contains(MESSAGE_PREFIX));
        // Orbit's pages go through it: none writes a message itself.
        for (name, content) in PAGE_FILES.iter().filter(|(name, _)| name.ends_with(".js")) {
            assert!(!content.contains(MESSAGE_PREFIX), "{name}");
        }
    }

    #[test]
    fn a_new_extension_is_only_in_the_space_it_was_added_in() {
        let root = scratch("members-new");
        let dir = root.join("a");
        extension_folder(&dir, "1");
        set_only_in(&dir, "profile-work");
        assert_eq!(state_in(&dir, "profile-work"), Some(true));
        assert_eq!(state_in(&dir, MAIN_PROFILE), None);
        assert!(!info(&dir).unwrap().enabled);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn spaces_turn_an_extension_off_and_drop_it_each_on_their_own() {
        let root = scratch("members-each");
        let dir = root.join("a");
        extension_folder(&dir, "1");
        set_only_in(&dir, MAIN_PROFILE);
        assert_eq!(set_state_in(&dir, "profile-work", Some(true)), 2);
        assert_eq!(set_state_in(&dir, MAIN_PROFILE, Some(false)), 2);
        assert_eq!(state_in(&dir, MAIN_PROFILE), Some(false));
        assert_eq!(state_in(&dir, "profile-work"), Some(true));
        assert_eq!(set_state_in(&dir, "profile-work", None), 1);
        assert_eq!(set_state_in(&dir, MAIN_PROFILE, None), 0);
        assert!(members(&dir).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn one_installed_before_spaces_had_extensions_stays_in_main() {
        let root = scratch("members-old");
        let (on, off) = (root.join("on"), root.join("off"));
        extension_folder(&on, "1");
        extension_folder(&off, "1");
        fs::write(off.join(DISABLED_MARKER), "").unwrap();
        assert_eq!(members(&on), Members::from([(MAIN_PROFILE.into(), true)]));
        assert_eq!(members(&off), Members::from([(MAIN_PROFILE.into(), false)]));
        // Adding it to a space keeps what main had.
        set_state_in(&off, "profile-work", Some(true));
        assert_eq!(state_in(&off, MAIN_PROFILE), Some(false));
        assert!(!off.join(DISABLED_MARKER).exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_update_keeps_the_spaces_an_extension_is_in() {
        let root = scratch("members-update");
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&target, "1");
        set_only_in(&target, "profile-work");
        extension_folder(&new, "2");
        install_update(&staged(&new, &target)).unwrap();
        assert_eq!(state_in(&target, "profile-work"), Some(true));
        assert_eq!(state_in(&target, MAIN_PROFILE), None);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn adding_one_a_space_already_has_elsewhere_keeps_its_files() {
        let root = scratch("install-for");
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&target, "1");
        fs::write(target.join("running.js"), "").unwrap();
        record_install(&target).unwrap();
        set_only_in(&target, MAIN_PROFILE);
        extension_folder(&new, "1");
        let installed = install_for(&staged(&new, &target), "profile-work").unwrap();
        assert!(target.join("running.js").exists());
        assert!(!new.exists());
        assert_eq!(state_in(&target, MAIN_PROFILE), Some(true));
        assert_eq!(state_in(&target, "profile-work"), Some(true));
        assert!(installed.enabled);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_first_install_from_a_space_is_that_space_s_alone() {
        let root = scratch("install-new");
        let (target, new) = (root.join("a"), root.join("staging-a"));
        extension_folder(&new, "1");
        let installed = install_for(&staged(&new, &target), "profile-work").unwrap();
        assert_eq!(
            members(&target),
            Members::from([("profile-work".into(), true)])
        );
        assert!(!installed.enabled);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_extension_installed_under_the_old_name_is_brought_over() {
        let dir = scratch("old-bridge");
        fs::write(
            dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "background":{"service_worker":"bg/bark_worker.js","type":"module"}}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.join("bg")).unwrap();
        fs::create_dir_all(dir.join("bark_bridge")).unwrap();
        fs::write(dir.join("bark_bridge/shim.js"), "old").unwrap();
        fs::write(dir.join("bark_bridge/host.html"), "old").unwrap();
        fs::write(
            dir.join("bg/bark_worker.js"),
            "// Bark's bridge 00\nimport '/bark_bridge/shim.js';\nimport '/bg/x.js';\n",
        )
        .unwrap();
        let page = "<head><script src=\"/bark_bridge/shim.js\"></script><title>bark_bridge</title>";
        fs::write(dir.join("popup.html"), page).unwrap();
        fs::write(dir.join("plain.html"), "<p>").unwrap();

        rename_old_bridge(&dir).unwrap();
        write_bridge(&dir).unwrap();
        restamp_worker(&dir).unwrap();

        assert!(!dir.join("bark_bridge").exists());
        assert!(!dir.join("bg/bark_worker.js").exists());
        assert_eq!(
            fs::read_to_string(dir.join("orbit_bridge/shim.js")).unwrap(),
            SHIM
        );
        assert_eq!(
            fs::read_to_string(dir.join("bg/orbit_worker.js")).unwrap(),
            format!(
                "{}import '/orbit_bridge/shim.js';\nimport '/bg/x.js';\n",
                worker_stamp()
            )
        );
        assert_eq!(
            read_manifest(&dir).unwrap()["background"]["service_worker"],
            "bg/orbit_worker.js"
        );
        // Only the tag the bridge put there, not what the page says itself.
        assert_eq!(
            fs::read_to_string(dir.join("popup.html")).unwrap(),
            "<head><script src=\"/orbit_bridge/shim.js\"></script><title>bark_bridge</title>"
        );
        assert_eq!(fs::read_to_string(dir.join("plain.html")).unwrap(), "<p>");
        // Nothing left to do the second time.
        let before = fs::read_to_string(dir.join("manifest.json")).unwrap();
        rename_old_bridge(&dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("manifest.json")).unwrap(),
            before
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_classic_worker_and_no_worker_come_over_too() {
        let classic = scratch("old-bridge-classic");
        fs::write(
            classic.join("manifest.json"),
            r#"{"manifest_version":3,"name":"A","version":"1",
                "background":{"service_worker":"bark_worker.js"}}"#,
        )
        .unwrap();
        fs::create_dir_all(classic.join("bark_bridge")).unwrap();
        fs::write(
            classic.join("bark_worker.js"),
            "// Bark's bridge 00\nimportScripts('/bark_bridge/shim.js', '/sw.js');\n",
        )
        .unwrap();
        fs::write(classic.join(OLD_DISABLED_MARKER), "").unwrap();
        assert!(!members(&classic)[MAIN_PROFILE]);
        write_bridge(&classic).unwrap();
        rename_old_bridge(&classic).unwrap();
        restamp_worker(&classic).unwrap();
        assert_eq!(
            fs::read_to_string(classic.join("orbit_worker.js")).unwrap(),
            format!(
                "{}importScripts('/orbit_bridge/shim.js', '/sw.js');\n",
                worker_stamp()
            )
        );
        assert!(!classic.join("bark_bridge").exists() && classic.join("orbit_bridge").is_dir());

        let none = scratch("old-bridge-none");
        extension_folder(&none, "1");
        fs::create_dir_all(none.join("bark_bridge")).unwrap();
        let before = fs::read_to_string(none.join("manifest.json")).unwrap();
        rename_old_bridge(&none).unwrap();
        assert_eq!(
            fs::read_to_string(none.join("manifest.json")).unwrap(),
            before
        );
        assert!(!none.join("bark_bridge").exists());
        for dir in [classic, none] {
            fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn pages_saved_under_the_old_folder_name_still_open() {
        let old = format!("chrome-extension://{CORE_ID}/bark_bridge/history.html?q=a");
        assert_eq!(
            current_address(&old),
            format!("chrome-extension://{CORE_ID}/{BRIDGE_DIR}/history.html?q=a")
        );
    }

    #[test]
    fn a_worker_wrapper_names_the_shim_it_loads() {
        let dir = scratch("stamp");
        fs::write(
            dir.join("manifest.json"),
            r#"{"background":{"service_worker":"bg/orbit_worker.js","type":"module"}}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.join("bg")).unwrap();
        let imports = "import '/orbit_bridge/shim.js';\nimport '/bg/x.js';\n";
        fs::write(dir.join("bg/orbit_worker.js"), imports).unwrap();
        restamp_worker(&dir).unwrap();
        let once = fs::read_to_string(dir.join("bg/orbit_worker.js")).unwrap();
        assert_eq!(once, format!("{}{imports}", worker_stamp()));
        // An older stamp is replaced, not stacked.
        fs::write(
            dir.join("bg/orbit_worker.js"),
            format!("// Orbit's bridge 00\n{imports}"),
        )
        .unwrap();
        restamp_worker(&dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("bg/orbit_worker.js")).unwrap(),
            once
        );
        // One with no background has nothing to stamp.
        fs::write(dir.join("manifest.json"), r#"{"name":"x"}"#).unwrap();
        restamp_worker(&dir).unwrap();
        fs::remove_dir_all(&dir).ok();
    }
}
