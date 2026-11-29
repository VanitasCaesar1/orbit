//! Each space can have a profile of its own, so its tabs sign in separately.
//!
//! A profile is a folder beside Chromium's `Default`, opened as a CEF request
//! context. It loads in the background the first time a page needs it, so
//! `activate` waits for it (see [`BrowserWindow::profile_ready_for`]).
//!
//! Each profile has extensions of its own, as Arc's spaces do. What Chromium
//! does, as tried on CEF 156:
//! - `--load-extension` loads every extension into every profile as it opens,
//!   each copy with its own storage. Orbit's own extension in each profile
//!   turns off there what that profile does not have (see
//!   `extensions::Members` and the hub per profile in `extensions.rs`).
//! - `Extensions.loadUnpacked` on the DevTools pipe acts on the main profile
//!   only, from any session. So an extension added to another profile's
//!   space starts there at the next launch, and Orbit offers a restart.
//! - The Web Store page gets `chrome.webstorePrivate` in a profile other than
//!   the main one, which would install behind Orbit's back; a page script
//!   takes it away (`page_scripts/web_store.js`).
//!
//! The space editor still asks the running browser whether extensions reached
//! a profile: it opens a page only Orbit's own extension can serve there.

use std::{path::PathBuf, time::Duration};

use gpui::{prelude::*, Context, Window};
use gpui_cef::{Webview, WebviewOptions};

use super::{BrowserWindow, Tab};

/// How often to look again at a profile that is still loading.
const PROFILE_POLL: Duration = Duration::from_millis(25);
/// How long a profile gets to load before Orbit says it could not open it.
const PROFILE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the check for extensions gives a page to load.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The profile the Agents space keeps its sign-ins in (see `agent.rs`). Its
/// folder is not `profile-` and a name, as every other profile's is, so no
/// space of the person's can share it, whatever they call their profiles.
pub(super) const AGENTS: &str = "\u{0}agents";
const AGENTS_FOLDER: &str = "agents-profile";

/// A profile's folder name, from its name. It goes in a path, and the name may
/// come from another browser's files, so anything but letters and digits goes.
pub(super) fn folder_name(name: &str) -> String {
    if name == AGENTS {
        return AGENTS_FOLDER.to_string();
    }
    let slug: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    format!("profile-{}", if slug.is_empty() { "unnamed" } else { slug })
}

/// Where a profile keeps its data. It has to sit directly in the profile root:
/// see [`WebviewOptions::profile`].
pub fn folder(name: &str) -> Option<PathBuf> {
    Some(crate::prefs::profile_dir()?.join(folder_name(name)))
}

/// Whether two profiles are one. Names that differ only in case or punctuation
/// share a folder, so they are the same profile.
pub fn same(a: Option<&str>, b: Option<&str>) -> bool {
    a.map(folder_name) == b.map(folder_name)
}

/// The profile a new tab with this address loads in: its space's, except that
/// Orbit's own pages stay in the main profile, where Orbit listens to them.
/// They are the only pages of an extension under the bridge's folder.
pub fn for_page(url: &str, space: Option<&str>) -> Option<String> {
    if url.starts_with("chrome-extension://") && url.contains("/orbit_bridge/") {
        return None;
    }
    space.map(str::to_string)
}

/// A name for a new profile that no other profile shares a folder with.
fn unused_name(wanted: &str, taken: &[String]) -> String {
    let free = |name: &str| !taken.iter().any(|other| same(Some(name), Some(other)));
    if free(wanted) {
        return wanted.to_string();
    }
    (2..)
        .map(|number| format!("{wanted} {number}"))
        .find(|name| free(name))
        .expect("numbers do not run out")
}

/// What the space dialog adds about a profile whose extensions were looked
/// for: nothing while that is not known, or they are there.
pub(super) fn note(extensions: Option<bool>) -> Option<&'static str> {
    (extensions == Some(false))
        .then_some("Extensions don't reach this profile, so use them in a space on Main.")
}

impl BrowserWindow {
    /// Whether a tab's profile can take a page yet. If it is still loading,
    /// the tab shows once it has.
    pub(super) fn profile_ready_for(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tab = self.all_tabs().find(|tab| tab.id == id);
        let Some(tab) = tab.filter(|tab| tab.webview.is_none()) else {
            return true;
        };
        // Its extensions start with it.
        self.start_extensions_for(tab.profile.as_deref(), cx);
        let Some(path) = tab.profile.as_deref().and_then(folder) else {
            return true;
        };
        if gpui_cef::profile_ready(&path) {
            return true;
        }
        // Whatever was asked for last is what shows.
        if self.waiting_for_profile.replace(id).is_some() {
            return false;
        }
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = Duration::ZERO;
            loop {
                cx.background_executor().timer(PROFILE_POLL).await;
                waited += PROFILE_POLL;
                let waiting = this.update_in(cx, |this, window, cx| {
                    let Some(id) = this.waiting_for_profile else {
                        return false;
                    };
                    let tab = this.all_tabs().find(|tab| tab.id == id);
                    let path = tab.and_then(|tab| tab.profile.as_deref().and_then(folder));
                    let ready = path.is_none_or(|path| gpui_cef::profile_ready(&path));
                    if !ready && waited < PROFILE_TIMEOUT {
                        return true;
                    }
                    this.waiting_for_profile = None;
                    if ready && this.links.splits.together(this.active, id) {
                        // The other half of a split: it loads as the split
                        // draws, and the keyboard stays where it is.
                        cx.notify();
                    } else if ready {
                        this.activate(id, window, cx);
                    } else {
                        this.show_toast("Couldn't open that profile", cx);
                    }
                    false
                });
                if !waiting.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
        false
    }

    /// Loads a tab out of sight, as `profile_ready_for` would show it: now,
    /// or once its profile has loaded. Nothing comes to the front, then or
    /// later, and a tab waiting to show is left to.
    pub(super) fn load_hidden_when_ready(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.all_tabs().find(|tab| tab.id == id);
        let Some(tab) = tab.filter(|tab| tab.webview.is_none()) else {
            return;
        };
        // Its extensions start with it.
        self.start_extensions_for(tab.profile.as_deref(), cx);
        let path = tab.profile.as_deref().and_then(folder);
        let Some(path) = path.filter(|path| !gpui_cef::profile_ready(path)) else {
            self.load_tab(id, true, window, cx);
            cx.notify();
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = Duration::ZERO;
            while !gpui_cef::profile_ready(&path) {
                if waited >= PROFILE_TIMEOUT {
                    // Left unloaded: it loads when it is picked.
                    return;
                }
                cx.background_executor().timer(PROFILE_POLL).await;
                waited += PROFILE_POLL;
            }
            this.update_in(cx, |this, window, cx| {
                // Still as it was: moved to another profile meanwhile, or
                // put to sleep, it loads when it is picked.
                let tab = this.all_tabs().find(|tab| tab.id == id);
                let same = tab.is_some_and(|tab| {
                    tab.webview.is_none()
                        && tab.resume_url.is_none()
                        && tab.profile.as_deref().and_then(folder).as_ref() == Some(&path)
                });
                if same {
                    this.load_tab(id, true, window, cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Puts a tab in a space's profile. Its page cannot come along: it
    /// unloads, to load again in the new profile, from the address it had.
    /// Says whether a page was lost.
    pub(super) fn change_tab_profile(
        &mut self,
        tab: &mut Tab,
        profile: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let profile = for_page(&tab.url(cx), profile.as_deref());
        if same(tab.profile.as_deref(), profile.as_deref()) {
            return false;
        }
        if !tab.pinned {
            tab.url = tab.url(cx);
            tab.title = tab.title(cx);
        } else if tab.webview.is_some() {
            tab.resume_url = Some(tab.url(cx));
        }
        tab.profile = profile;
        let Some(webview) = tab.webview.take() else {
            return false;
        };
        webview.read(cx).set_hidden(true);
        self.floated.remove(&tab.id);
        if self.active == Some(tab.id) {
            self.reload_in_profile = Some(tab.id);
        }
        true
    }

    /// Loads the tab showing again, if a change of profile took its page.
    pub(super) fn reload_moved_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.reload_in_profile.take() else {
            return;
        };
        if self.active != Some(id) {
            return;
        }
        let this = cx.entity();
        window.defer(cx, move |window, cx| {
            this.update(cx, |this, cx| this.activate(id, window, cx));
        });
    }

    /// Every profile in use, main first.
    pub(super) fn known_profiles(&self) -> Vec<Option<String>> {
        let spaces = self.spaces.iter().filter_map(|space| space.profile.clone());
        let favorites = self.spaces.iter().flat_map(|space| &space.favorites);
        let favorites = favorites.filter_map(|tab| tab.profile.clone());
        let mut known: Vec<String> = Vec::new();
        for name in spaces.chain(favorites) {
            if !known.iter().any(|other| same(Some(other), Some(&name))) {
                known.push(name);
            }
        }
        known.sort_by_key(|name| name.to_lowercase());
        std::iter::once(None)
            .chain(known.into_iter().map(Some))
            .collect()
    }

    /// Moves the current space to a profile. Its tabs unload, and sign in
    /// there the next time they open.
    pub(super) fn set_space_profile(
        &mut self,
        profile: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if same(self.space().profile.as_deref(), profile.as_deref()) {
            return;
        }
        let mut tabs = std::mem::take(&mut self.spaces[self.current].tabs);
        for tab in &mut tabs {
            self.change_tab_profile(tab, profile.clone(), cx);
        }
        let space = &mut self.spaces[self.current];
        space.tabs = tabs;
        space.profile = profile;
        self.save_spaces(cx);
        self.check_extensions_reach(window, cx);
        self.show_toast("Profile changed. Open tabs reload in it.", cx);
    }

    /// A new profile for the current space, named after it.
    pub(super) fn new_space_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let taken: Vec<String> = self.known_profiles().into_iter().flatten().collect();
        let name = unused_name(self.space().name.trim(), &taken);
        self.set_space_profile(Some(name), window, cx);
    }

    /// Finds out whether extensions reached the current space's profile, by
    /// asking it for a page only Orbit's own extension has. See the top of this
    /// file for why it has to be asked.
    pub(super) fn check_extensions_reach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.space().profile.clone() else {
            return;
        };
        let (Some(path), Some(base)) = (folder(&profile), Self::core_page_base()) else {
            return;
        };
        if self.profile_extensions.contains_key(&profile) {
            return;
        }
        self.profile_extensions.insert(profile.clone(), None);
        let url = format!("{base}{}", crate::extensions::PROBE_PATH);
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = Duration::ZERO;
            while !gpui_cef::profile_ready(&path) && waited < PROFILE_TIMEOUT {
                cx.background_executor().timer(PROFILE_POLL).await;
                waited += PROFILE_POLL;
            }
            let probe = this.update_in(cx, |_, window, cx| {
                cx.new(|cx| {
                    Webview::new(
                        window,
                        cx,
                        WebviewOptions {
                            frame_rate: 1,
                            profile: Some(path),
                            ..WebviewOptions::url(url)
                        },
                    )
                })
            });
            let Ok(probe) = probe else { return };
            let mut reached = false;
            let mut waited = Duration::ZERO;
            while !reached && waited < PROBE_TIMEOUT {
                cx.background_executor().timer(PROFILE_POLL).await;
                waited += PROFILE_POLL;
                reached =
                    probe.read_with(cx, |page, _| page.title() == crate::extensions::PROBE_TITLE);
            }
            this.update(cx, |this, cx| {
                this.profile_extensions.insert(profile, Some(reached));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_cannot_leave_the_root() {
        for hostile in ["../../etc", "..", "a/b", "/etc/passwd", "a\\b", "\0x"] {
            let name = folder_name(hostile);
            assert!(name.starts_with("profile-"), "{name}");
            assert!(!name.contains(['/', '\\', '.', '\0']), "{name}");
        }
        assert_eq!(folder_name(".."), "profile-unnamed");
    }

    #[test]
    fn a_profile_folder_sits_directly_in_the_root() {
        // CEF keeps anything deeper in memory only.
        let name = folder_name("Client Work/Archive");
        assert_eq!(name, "profile-client-work-archive");
        assert_eq!(std::path::Path::new(&name).components().count(), 1);
    }

    #[test]
    fn names_can_be_in_any_language() {
        assert_eq!(folder_name("Företag"), "profile-företag");
    }

    #[test]
    fn names_that_differ_only_in_case_are_one_profile() {
        assert!(same(Some("Work"), Some("WORK")));
        assert!(same(Some("Client work"), Some("client-work")));
        assert!(!same(Some("Work"), Some("Home")));
        assert!(!same(None, Some("Main")));
        assert!(same(None, None));
    }

    #[test]
    fn a_new_profile_takes_a_folder_of_its_own() {
        let taken = ["Work".to_string(), "work 2".to_string()];
        assert_eq!(unused_name("Home", &taken), "Home");
        assert_eq!(unused_name("WORK", &taken), "WORK 3");
    }

    #[test]
    fn only_orbit_s_own_pages_stay_in_the_main_profile() {
        assert_eq!(
            for_page(
                "chrome-extension://abc/orbit_bridge/welcome.html",
                Some("Work")
            ),
            None
        );
        assert_eq!(
            for_page("chrome-extension://abc/popup.html", Some("Work")).as_deref(),
            Some("Work")
        );
        assert_eq!(
            for_page("https://a.example/", Some("Work")).as_deref(),
            Some("Work")
        );
        assert_eq!(for_page("https://a.example/", None), None);
    }

    #[test]
    fn the_editor_never_promises_extensions_it_has_not_seen() {
        assert!(note(None).is_none() && note(Some(true)).is_none());
        assert!(note(Some(false)).is_some_and(|text| text.contains("don't reach")));
    }
}
