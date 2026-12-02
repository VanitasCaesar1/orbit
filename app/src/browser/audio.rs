//! Which tabs are making sound: a speaker on the row that mutes the tab, and
//! controls in the sidebar for what is playing in another one.
//!
//! The page script `audio.js` reports for each frame what its media elements
//! are doing. Any script in the page can post the same thing, so a report is
//! only ever trusted for what the tab's row shows.

use std::collections::HashMap;

use gpui::{div, prelude::*, px, rgba, AnyElement, Context, ElementId, Entity, SharedString};
use gpui_cef::{Webview, WebviewEvent};
use serde_json::Value;

use super::{BrowserWindow, Tab};
use crate::style::*;

/// What the script's messages start with, among a page's messages.
const MESSAGE_PREFIX: &str = "orbit-audio:";
/// The longest report the script sends has room to spare in this.
const MAX_REPORT: usize = 128;
const MAX_FRAME_ID: usize = 32;
/// How many frames of one tab are listened to. A page can make up any number.
const MAX_FRAMES: usize = 32;

/// Pauses what is playing, and marks it for [`RESUME`].
const PAUSE: &str = r#"document.querySelectorAll('video, audio').forEach(media => {
  if (!media.paused) { media.orbitPaused = true; media.pause(); }
})"#;
const RESUME: &str = r#"document.querySelectorAll('video, audio').forEach(media => {
  if (media.orbitPaused) { delete media.orbitPaused; media.play().catch(() => {}); }
})"#;

/// Has every frame say again what it is doing.
const REPORT_AGAIN: &str = "dispatchEvent(new Event('orbit-audio-again'))";

/// What one frame says about itself.
#[derive(Debug, PartialEq, Eq)]
struct AudioReport {
    frame: String,
    playing: bool,
    audible: bool,
}

/// The report in a message from the page, if it is one and it makes sense.
fn parse_report(message: &str) -> Option<AudioReport> {
    let body = message.strip_prefix(MESSAGE_PREFIX)?;
    if body.len() > MAX_REPORT {
        return None;
    }
    let report: Value = serde_json::from_str(body).ok()?;
    let frame = report.get("frame")?.as_str()?;
    if frame.is_empty() || frame.len() > MAX_FRAME_ID {
        return None;
    }
    let playing = report.get("playing")?.as_bool()?;
    let audible = report.get("audible")?.as_bool()?;
    Some(AudioReport {
        frame: frame.to_string(),
        playing,
        audible: playing && audible,
    })
}

#[derive(Default)]
struct TabAudio {
    /// The frames playing something, and whether each can be heard.
    frames: HashMap<String, bool>,
    /// Paused from the sidebar, so the sidebar keeps offering to resume it.
    paused_here: bool,
    /// When it last started playing, on `AudioState::clock`.
    started: u64,
}

impl TabAudio {
    fn is_playing(&self) -> bool {
        !self.frames.is_empty()
    }

    fn is_audible(&self) -> bool {
        self.frames.values().any(|audible| *audible)
    }
}

/// One window's tabs with something playing.
#[derive(Default)]
pub(super) struct AudioState {
    tabs: HashMap<u64, TabAudio>,
    /// Counts reports, which orders tabs by when they started.
    clock: u64,
}

impl AudioState {
    /// Takes in a report for `tab`. Says whether that changes anything shown.
    fn report(&mut self, tab: u64, report: AudioReport) -> bool {
        self.clock += 1;
        let clock = self.clock;
        let audio = self.tabs.entry(tab).or_default();
        let was_playing = audio.is_playing();
        let changed = if !report.playing {
            audio.frames.remove(&report.frame).is_some()
        } else if audio.frames.len() < MAX_FRAMES || audio.frames.contains_key(&report.frame) {
            audio.frames.insert(report.frame, report.audible) != Some(report.audible)
        } else {
            false
        };
        if audio.is_playing() {
            audio.paused_here = false;
            if !was_playing {
                audio.started = clock;
            }
        } else if !audio.paused_here {
            self.tabs.remove(&tab);
        }
        changed
    }

    fn is_playing(&self, tab: u64) -> bool {
        self.tabs.get(&tab).is_some_and(TabAudio::is_playing)
    }

    pub(super) fn is_audible(&self, tab: u64) -> bool {
        self.tabs.get(&tab).is_some_and(TabAudio::is_audible)
    }

    /// The tab was paused from the sidebar.
    fn paused_here(&mut self, tab: u64) {
        if let Some(audio) = self.tabs.get_mut(&tab) {
            audio.paused_here = true;
        }
    }

    /// The tab is on show, so it needs no controls of its own any more.
    pub(super) fn tab_shown(&mut self, tab: u64) {
        if let Some(audio) = self.tabs.get_mut(&tab) {
            audio.paused_here = false;
        }
    }

    fn forget(&mut self, tab: u64) {
        self.tabs.remove(&tab);
    }

    /// The tab the sidebar's controls are for: the last to start of those
    /// that can be heard, or else the last paused there, leaving out any
    /// `skip` says to. A video playing without sound gets none: pages stop
    /// those themselves once their tab is left, and the controls only showed
    /// for the moment that took.
    fn player(&self, skip: impl Fn(u64) -> bool) -> Option<u64> {
        self.tabs
            .iter()
            .filter(|(id, audio)| !skip(**id) && (audio.is_audible() || audio.paused_here))
            .max_by_key(|(_, audio)| (audio.is_audible(), audio.started))
            .map(|(id, _)| *id)
    }
}

impl BrowserWindow {
    /// Follows what a new webview's media elements are doing.
    pub(super) fn watch_audio(tab_id: u64, webview: &Entity<Webview>, cx: &mut Context<Self>) {
        cx.subscribe(webview, move |this, _, event: &WebviewEvent, cx| {
            match event {
                WebviewEvent::Message(message) => {
                    if let Some(report) = parse_report(message) {
                        let was_audible = this.page_ui.audio.is_audible(tab_id);
                        if this.page_ui.audio.report(tab_id, report) {
                            if !was_audible && this.page_ui.audio.is_audible(tab_id) {
                                this.allow_float_of(tab_id, cx);
                            }
                            cx.notify();
                        }
                    }
                }
                // A process that died told nobody it stopped playing.
                WebviewEvent::Crashed(_) => {
                    this.page_ui.audio.forget(tab_id);
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        cx.observe_release(webview, move |this, _, _| {
            this.page_ui.audio.forget(tab_id);
        })
        .detach();
    }

    /// A page came from another window, which is the one that heard from it.
    pub(super) fn ask_audio_again(webview: &Entity<Webview>, cx: &mut Context<Self>) {
        webview.read(cx).eval_in_all_frames(REPORT_AGAIN);
    }

    fn toggle_tab_muted(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(page) = self.page_of(tab_id) else {
            return;
        };
        let page = page.read(cx);
        page.set_audio_muted(!page.is_audio_muted());
        cx.notify();
    }

    /// Mutes or unmutes every tab with a page. Sleeping tabs have no sound
    /// to mute.
    pub(super) fn set_all_muted(&mut self, muted: bool, cx: &mut Context<Self>) {
        for tab in self.all_tabs() {
            if let Some(page) = &tab.webview {
                page.read(cx).set_audio_muted(muted);
            }
        }
        cx.notify();
    }

    fn toggle_playback(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(page) = self.page_of(tab_id) else {
            return;
        };
        if self.page_ui.audio.is_playing(tab_id) {
            page.read(cx).eval_in_all_frames(PAUSE);
            self.page_ui.audio.paused_here(tab_id);
        } else {
            page.read(cx).eval_in_all_frames(RESUME);
        }
        cx.notify();
    }

    /// The speaker on a tab's row, while the tab can be heard or is muted.
    /// Pressing it mutes the tab, or lets it be heard again.
    pub(super) fn render_audio_button(
        &self,
        tab: &Tab,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let muted = tab.webview.as_ref()?.read(cx).is_audio_muted();
        if !muted && !self.page_ui.audio.is_audible(tab.id) {
            return None;
        }
        let id = tab.id;
        Some(
            self.icon_button(
                ElementId::NamedInteger("mute-tab".into(), id),
                if muted { "volume-3" } else { "volume" },
                true,
                cx,
                move |this, _, cx| this.toggle_tab_muted(id, cx),
            )
            .aria_label(if muted { "Unmute Tab" } else { "Mute Tab" })
            .into_any_element(),
        )
    }

    /// Controls for what is playing in another tab. A call has its own, in the
    /// call window.
    pub(super) fn render_media_controls(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let in_call = |id: u64| {
            self.all_tabs().any(|tab| {
                tab.id == id
                    && tab
                        .webview
                        .as_ref()
                        .is_some_and(|page| page.read(cx).media_access().any())
            })
        };
        // A tab moved to another window stays in `audio` until its page goes.
        let gone = |id: u64| !self.all_tabs().any(|tab| tab.id == id);
        let skip = |id: u64| Some(id) == self.active || in_call(id) || gone(id);
        let id = self.page_ui.audio.player(skip)?;
        let tab = self.all_tabs().find(|tab| tab.id == id)?;
        let title = SharedString::from(tab.title(cx));
        let tab_icon = Self::render_tab_icon(tab, rgba(colors().text_dim).into());
        let playing = self.page_ui.audio.is_playing(id);
        Some(
            glass(div())
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .h(px(36.))
                .pl_2()
                .pr(px(4.))
                .mb(px(4.))
                .rounded(px(10.))
                .text_sm()
                .text_color(rgba(colors().text_dim))
                .child(tab_icon)
                .child(div().flex_1().min_w_0().truncate().child(title))
                .child(
                    self.icon_button(
                        "media-playback",
                        if playing {
                            "player-pause"
                        } else {
                            "player-play"
                        },
                        true,
                        cx,
                        move |this, _, cx| this.toggle_playback(id, cx),
                    )
                    .aria_label(if playing { "Pause" } else { "Play" }),
                )
                .child(
                    self.icon_button(
                        "media-show-tab",
                        "arrow-right",
                        true,
                        cx,
                        move |this, window, cx| this.activate(id, window, cx),
                    )
                    .aria_label("Show Tab"),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(frame: &str, playing: bool, audible: bool) -> AudioReport {
        AudioReport {
            frame: frame.into(),
            playing,
            audible,
        }
    }

    #[test]
    fn a_report_reads_back_from_its_message() {
        assert_eq!(
            parse_report(r#"orbit-audio:{"frame":"a1","playing":true,"audible":true}"#),
            Some(report("a1", true, true))
        );
    }

    #[test]
    fn someone_else_s_message_is_not_a_report() {
        assert_eq!(parse_report(r#"orbit-call:{"mic":true}"#), None);
        assert_eq!(parse_report("orbit-audio:"), None);
    }

    #[test]
    fn a_report_that_does_not_add_up_is_dropped() {
        for message in [
            "orbit-audio:not json",
            "orbit-audio:[1,2]",
            r#"orbit-audio:{"frame":"a"}"#,
            r#"orbit-audio:{"frame":1,"playing":true,"audible":true}"#,
            r#"orbit-audio:{"frame":"","playing":true,"audible":true}"#,
            r#"orbit-audio:{"frame":"a","playing":"yes","audible":true}"#,
        ] {
            assert_eq!(parse_report(message), None, "{message}");
        }
    }

    #[test]
    fn an_oversized_report_is_not_even_read() {
        let frame = "a".repeat(MAX_FRAME_ID + 1);
        let message = format!(r#"orbit-audio:{{"frame":"{frame}","playing":true,"audible":true}}"#);
        assert_eq!(parse_report(&message), None);
        let message = format!("orbit-audio:{}", " ".repeat(MAX_REPORT + 1));
        assert_eq!(parse_report(&message), None);
    }

    #[test]
    fn nothing_is_heard_from_what_is_not_playing() {
        let message = r#"orbit-audio:{"frame":"a","playing":false,"audible":true}"#;
        assert_eq!(parse_report(message), Some(report("a", false, false)));
    }

    #[test]
    fn a_tab_is_heard_while_any_of_its_frames_is() {
        let mut audio = AudioState::default();
        assert!(audio.report(1, report("a", true, true)));
        assert!(audio.report(1, report("b", true, false)));
        assert!(audio.is_audible(1));
        assert!(audio.report(1, report("a", false, false)));
        assert!(!audio.is_audible(1));
        assert!(audio.is_playing(1));
        assert!(audio.report(1, report("b", false, false)));
        assert!(!audio.is_playing(1));
    }

    #[test]
    fn saying_the_same_thing_again_changes_nothing() {
        let mut audio = AudioState::default();
        assert!(audio.report(1, report("a", true, true)));
        assert!(!audio.report(1, report("a", true, true)));
        assert!(!audio.report(2, report("z", false, false)));
    }

    #[test]
    fn a_page_cannot_make_up_frames_without_end() {
        let mut audio = AudioState::default();
        for frame in 0..MAX_FRAMES * 3 {
            audio.report(1, report(&frame.to_string(), true, true));
        }
        assert_eq!(audio.tabs[&1].frames.len(), MAX_FRAMES);
        // One already known can still say it stopped.
        assert!(audio.report(1, report("0", false, false)));
    }

    #[test]
    fn a_video_without_sound_gets_no_controls() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, false));
        assert_eq!(audio.player(|_| false), None);
        audio.report(1, report("a", true, true));
        assert_eq!(audio.player(|_| false), Some(1));
    }

    #[test]
    fn the_sidebar_follows_the_last_tab_to_start() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, true));
        audio.report(2, report("b", true, true));
        assert_eq!(audio.player(|_| false), Some(2));
        assert_eq!(audio.player(|id| id == 2), Some(1));
        assert_eq!(audio.player(|_| true), None);
    }

    #[test]
    fn a_tab_paused_on_its_own_leaves_the_sidebar() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, true));
        audio.report(1, report("a", false, false));
        assert_eq!(audio.player(|_| false), None);
    }

    #[test]
    fn a_tab_paused_from_the_sidebar_stays_there_to_be_resumed() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, true));
        audio.paused_here(1);
        audio.report(1, report("a", false, false));
        assert_eq!(audio.player(|_| false), Some(1));
        audio.report(1, report("a", true, true));
        assert!(!audio.tabs[&1].paused_here);
    }

    #[test]
    fn something_playing_goes_ahead_of_something_paused() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, true));
        audio.paused_here(1);
        audio.report(1, report("a", false, false));
        audio.report(2, report("b", true, true));
        audio.report(2, report("b", false, false));
        audio.report(3, report("c", true, true));
        assert_eq!(audio.player(|_| false), Some(3));
        audio.report(1, report("a", true, true));
        assert_eq!(audio.player(|_| false), Some(1));
    }

    #[test]
    fn going_to_a_paused_tab_takes_it_off_the_sidebar() {
        let mut audio = AudioState::default();
        audio.report(1, report("a", true, true));
        audio.paused_here(1);
        audio.report(1, report("a", false, false));
        audio.tab_shown(1);
        assert_eq!(audio.player(|_| false), None);
    }
}
