//! Picture in Picture, the way Arc does it: leaving a tab with a video you
//! are watching floats the video above everything, and coming back to the tab
//! puts it back in the page. On every site, unless it is turned off in
//! Settings.
//!
//! The browser floats it, as Chrome's own media controls do (see
//! `Webview::float_video`): nothing is done in the page's name, so the page
//! is given no click it could use for anything else. Only a CEF built with
//! the patches in `patches/cef` can; with any other, videos float only from
//! the Picture in Picture command.
//!
//! A tab in a call is left alone: its own window follows it.

use gpui::{App, Context};

use super::BrowserWindow;

/// How often, and how far apart, a tab come back to before its video was up
/// looks again to put it back: two seconds, for a page that floats its own.
const LANDING_TRIES: usize = 10;
const LANDING_WAIT: std::time::Duration = std::time::Duration::from_millis(200);
/// How long after a WebKit page is asked to float to look whether it did:
/// past the page's own wait (`Webview::video_floats`).
const FLOAT_CONFIRM_WAIT: std::time::Duration = std::time::Duration::from_millis(2500);

/// The command: puts back whatever is floating, or else floats the video that
/// is playing, or failing that the largest. It runs as the user's own click,
/// which it is: the command was theirs.
///
/// A video the page marked `disablePictureInPicture` floats too, as in Arc
/// and Safari: Netflix marks its player so, and the user asked for exactly
/// this. The mark comes off the one video being floated.
const TOGGLE: &str = r#"(() => {
  if (document.pictureInPictureElement) {
    document.exitPictureInPicture().catch(() => {});
    return;
  }
  const area = video => video.clientWidth * video.clientHeight;
  const playing = video => (video.paused || video.ended ? 0 : 1);
  const video = [...document.querySelectorAll('video')]
    .filter(video => video.readyState > 0)
    .sort((a, b) => playing(b) - playing(a) || area(b) - area(a))[0];
  if (!video) return;
  video.disablePictureInPicture = false;
  video.requestPictureInPicture().catch(() => {});
})()"#;

/// Lets the videos being watched with sound float when their tab is left.
/// Chromium offers to float only a video the page has not marked
/// `disablePictureInPicture`, so the mark comes off what plays with its sound
/// on, which is all that leaving the tab would float.
const ALLOW_FLOAT: &str = r#"document.querySelectorAll('video').forEach(video => {
  if (video.disablePictureInPicture && !video.paused && !video.muted && video.volume > 0) {
    video.disablePictureInPicture = false;
  }
})"#;

/// After [`ALLOW_FLOAT`] on a tab left, how often, and how far apart, it is
/// asked again to float: the page tells Chromium in a moment, not at once.
const ALLOW_TRIES: usize = 5;
const ALLOW_WAIT: std::time::Duration = std::time::Duration::from_millis(150);

impl BrowserWindow {
    /// A tab is about to stop showing. If a video in it is being watched with
    /// its sound on, it floats.
    pub(super) fn float_video_of(&mut self, id: u64, cx: &mut Context<Self>) {
        if !crate::settings::current().float_videos {
            return;
        }
        let tab = self.all_tabs().find(|tab| tab.id == id);
        let Some(webview) = tab.and_then(|tab| tab.webview.as_ref()) else {
            return;
        };
        let webview = webview.read(cx);
        // A WebKit page says nothing of its sound (`audio.js` is Chromium's):
        // the page is asked, and floats only what it plays with sound.
        let webkit = webview.engine() == gpui_cef::Engine::WebKit;
        if !webkit && !self.page_ui.audio.is_audible(id) {
            return;
        }
        // A call pops out as a window of its own, with the whole page in it.
        if webview.media_access().any() || webview.is_audio_muted() {
            return;
        }
        // A streaming site's trailer, playing by itself while you browse.
        if plays_trailers(&webview.url()) {
            return;
        }
        // Floating already, or on its way: once is enough.
        if self.floated.contains(&id) {
            return;
        }
        let floated = webview.float_video();
        log::info!("leaving tab {id} with sound: floated its video: {floated}");
        if floated {
            self.floated.insert(id);
            if webkit {
                self.forget_float_unless_up(id, cx);
            }
            return;
        }
        // Most likely a video the page marked not to float that started after
        // its sound did, such as the next episode: lift the mark, ask again.
        if webview.can_float_video() {
            return;
        }
        webview.eval_in_all_frames(ALLOW_FLOAT);
        self.float_once_let(id, cx);
    }

    /// Asks `id`'s page to float again a few times, while the page tells
    /// Chromium its video may float now.
    fn float_once_let(&mut self, id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..ALLOW_TRIES {
                cx.background_executor().timer(ALLOW_WAIT).await;
                let done = this
                    .update(cx, |this, cx| {
                        // Back on it, or floated meanwhile: nothing to do.
                        if this.floated.contains(&id)
                            || this.tabs_showing().any(|showing| showing == id)
                        {
                            return true;
                        }
                        let Some(webview) = this.page_of(id) else {
                            return true;
                        };
                        let floated = webview.read(cx).float_video();
                        if floated {
                            log::info!("tab {id}: floated its video once let");
                            this.floated.insert(id);
                        }
                        floated
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// A WebKit page asked to float says a moment later whether a video came
    /// up: it may have had none playing with sound, or been refused. If none
    /// did, there is nothing to put back, and the tab is not kept awake for
    /// it (see `idle.rs`).
    fn forget_float_unless_up(&mut self, id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FLOAT_CONFIRM_WAIT).await;
            this.update(cx, |this, cx| {
                if this.floated.contains(&id) && this.video_floats(id, cx) == Some(false) {
                    log::info!("tab {id}: nothing of it floated");
                    this.floated.remove(&id);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Whether a video of `id`'s page floats, where its page says so: see
    /// `Webview::video_floats`.
    fn video_floats(&self, id: u64, cx: &App) -> Option<bool> {
        let tab = self.all_tabs().find(|tab| tab.id == id)?;
        tab.webview.as_ref()?.read(cx).video_floats()
    }

    /// Whether `id` has a video floating that Orbit floated from it, for
    /// keeping the tab awake. A WebKit page says whether it still does: the
    /// float may have been closed while the tab was away.
    pub(super) fn keeps_floating(&self, id: u64, cx: &App) -> bool {
        self.floated.contains(&id) && self.video_floats(id, cx) != Some(false)
    }

    /// A tab started to be heard. A video in it the page marked not to float
    /// is let float, so that leaving the tab floats it like any other.
    pub(super) fn allow_float_of(&self, id: u64, cx: &App) {
        if !crate::settings::current().float_videos {
            return;
        }
        if let Some(webview) = self.page_of(id) {
            webview.read(cx).eval_in_all_frames(ALLOW_FLOAT);
        }
    }

    /// A tab shows again. A video Orbit floated from it goes back in; one the
    /// user or the page floated stays up.
    ///
    /// The tab stays in `floated` until its video is back: floating takes a
    /// moment, so a tab left and shown again before its video was up still
    /// has it put back once it is, and leaving it again meanwhile asks for
    /// nothing twice.
    pub(super) fn land_video_of(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.floated.contains(&id) {
            return;
        }
        if self.unfloat(id, cx) {
            log::info!("tab {id} shows again: nothing of it floats now");
            self.floated.remove(&id);
            return;
        }
        cx.spawn(async move |this, cx| {
            for left in (0..LANDING_TRIES).rev() {
                cx.background_executor().timer(LANDING_WAIT).await;
                let done = this
                    .update(cx, |this, cx| {
                        // Landed already, or the tab went away: nothing to do.
                        // Hidden again: it stays floating, and lands when the
                        // tab next shows.
                        if !this.floated.contains(&id)
                            || !this.tabs_showing().any(|showing| showing == id)
                        {
                            return true;
                        }
                        // Back, or never coming: the float was refused or the
                        // user closed it.
                        if this.unfloat(id, cx) || left == 0 {
                            log::info!(
                                "tab {id} shows again: landed or given up ({left} tries left)"
                            );
                            this.floated.remove(&id);
                            return true;
                        }
                        false
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// Puts back the video floating from `id`'s page, if one is.
    fn unfloat(&self, id: u64, cx: &App) -> bool {
        let tab = self.all_tabs().find(|tab| tab.id == id);
        tab.and_then(|tab| tab.webview.as_ref())
            .is_some_and(|webview| webview.read(cx).unfloat_video())
    }

    /// The tab showing and the other half of its split, if it has one.
    fn tabs_showing(&self) -> impl Iterator<Item = u64> {
        let partner = self.active.and_then(|active| self.partner_in_view(active));
        self.active.into_iter().chain(partner)
    }

    /// What is showing is about to give way to another tab or space.
    pub(super) fn float_videos_showing(&mut self, cx: &mut Context<Self>) {
        let showing: Vec<u64> = self.tabs_showing().collect();
        for id in showing {
            self.float_video_of(id, cx);
        }
    }

    /// What was put away is showing again.
    pub(super) fn land_videos_showing(&mut self, cx: &mut Context<Self>) {
        let showing: Vec<u64> = self.tabs_showing().collect();
        for id in showing {
            self.land_video_of(id, cx);
        }
    }

    /// The Picture in Picture command, for the page showing.
    pub(super) fn toggle_picture_in_picture(&mut self, cx: &mut Context<Self>) {
        if let Some(webview) = self.active_webview() {
            let webview = webview.read(cx);
            // A WebKit page's own command runs where the page cannot reach.
            if !webview.toggle_webkit_float() {
                webview.eval_as_user(TOGGLE);
            }
        }
    }
}

/// Streaming sites that play trailers with their sound on while you browse,
/// and where on each the real player is. Leaving one of these sites
/// anywhere else floats nothing: the trailer was not being watched.
const TRAILER_SITES: &[(&str, &str)] = &[("netflix.com", "/watch/")];

/// Whether `url` is a page of a [`TRAILER_SITES`] site away from its player.
fn plays_trailers(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    TRAILER_SITES.iter().any(|(site, player)| {
        let on_site = host == *site || host.ends_with(&format!(".{site}"));
        on_site && !path.starts_with(player)
    })
}

#[cfg(test)]
mod trailer_tests {
    use super::plays_trailers;

    #[test]
    fn netflix_floats_only_from_its_player() {
        assert!(plays_trailers("https://www.netflix.com/browse"));
        assert!(plays_trailers("https://www.netflix.com/title/80057281"));
        assert!(plays_trailers("https://netflix.com/"));
        assert!(!plays_trailers(
            "https://www.netflix.com/watch/80057281?trackId=1"
        ));
        assert!(!plays_trailers("https://www.youtube.com/watch?v=x"));
        assert!(!plays_trailers("https://notnetflix.com/browse"));
        assert!(!plays_trailers(
            "https://evil.example/www.netflix.com/browse"
        ));
    }
}
