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

/// The command: puts back whatever is floating, or else floats the video that
/// is playing, or failing that the largest. It runs as the user's own click,
/// which it is: the command was theirs.
const TOGGLE: &str = r#"(() => {
  if (document.pictureInPictureElement) {
    document.exitPictureInPicture().catch(() => {});
    return;
  }
  const area = video => video.clientWidth * video.clientHeight;
  const playing = video => (video.paused || video.ended ? 0 : 1);
  const video = [...document.querySelectorAll('video')]
    .filter(video => video.readyState > 0 && !video.disablePictureInPicture)
    .sort((a, b) => playing(b) - playing(a) || area(b) - area(a))[0];
  if (video) video.requestPictureInPicture().catch(() => {});
})()"#;

impl BrowserWindow {
    /// A tab is about to stop showing. If a video in it is being watched with
    /// its sound on, it floats.
    pub(super) fn float_video_of(&mut self, id: u64, cx: &App) {
        if !crate::settings::current().float_videos || !self.page_ui.audio.is_audible(id) {
            return;
        }
        let tab = self.all_tabs().find(|tab| tab.id == id);
        let Some(webview) = tab.and_then(|tab| tab.webview.as_ref()) else {
            return;
        };
        let webview = webview.read(cx);
        // A call pops out as a window of its own, with the whole page in it.
        if webview.media_access().any() || webview.is_audio_muted() {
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
    pub(super) fn float_videos_showing(&mut self, cx: &App) {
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
            webview.read(cx).eval_as_user(TOGGLE);
        }
    }
}
