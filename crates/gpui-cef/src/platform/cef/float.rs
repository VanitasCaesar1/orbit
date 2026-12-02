//! Picture in Picture that the browser starts, from the functions
//! `patches/cef/cef-media-float.patch` adds to the framework. A page's video
//! floats as it does from Chrome's own media controls: nothing is done in
//! the page's name, so the page gets no click to use for anything else. A
//! CEF without the patch has none of them, and nothing floats this way.

use std::{ffi::c_int, path::Path, sync::OnceLock};

/// Enters Picture in Picture for `video`, by the standard API and else by
/// WebKit's own, saying why when neither will. With `ours` set, the video is
/// marked as floated by Orbit, to come back when its tab shows again.
macro_rules! webkit_enter {
    () => {
        r#"  video.removeAttribute('disablepictureinpicture');
  if (ours) video.orbitFloated = true;
  delete video.orbitLand;
  let waiting = true;
  const landed = () => {
    waiting = false;
    if (!video.orbitLand) return;
    delete video.orbitLand;
    delete video.orbitFloated;
    if (document.pictureInPictureElement === video) {
      document.exitPictureInPicture().catch(() => {});
    } else if (video.webkitPresentationMode === 'picture-in-picture') {
      video.webkitSetPresentationMode('inline');
    }
  };
  const legacy = error => {
    const said = error ? `${error.name}: ${error.message}` : 'no requestPictureInPicture';
    if (video.webkitSupportsPresentationMode?.('picture-in-picture')) {
      // A page may have put its mark back meanwhile.
      video.removeAttribute('disablepictureinpicture');
      video.addEventListener('webkitpresentationmodechanged', landed, { once: true });
      video.webkitSetPresentationMode('picture-in-picture');
      setTimeout(() => {
        if (waiting && video.webkitPresentationMode !== 'picture-in-picture' &&
            document.pictureInPictureElement !== video) {
          why(`${said}; WebKit's own way did not take either ` +
              `(mode ${video.webkitPresentationMode})`);
        }
      }, 1000);
    } else {
      waiting = false;
      delete video.orbitFloated;
      delete video.orbitLand;
      why(`${said}; WebKit's own way is not offered for this video`);
    }
  };
  if (video.requestPictureInPicture) {
    video.requestPictureInPicture().then(landed, legacy);
  } else {
    legacy();
  }
"#
    };
}
use webkit_enter as WEBKIT_ENTER;

/// Floats a WebKit page's video playing with its sound on, unless something
/// of the page floats already. Run in our own world
/// (`WebKitPage::eval_in_our_world`), where the page cannot replace what it
/// calls, as the user's gesture, which entering Picture in Picture needs. A
/// video the page marked `disablePictureInPicture` floats too, as in Safari's
/// own menu: Netflix marks its player so. The video is marked as Orbit's, for
/// [`WEBKIT_UNFLOAT`], which may ask for it back before it is up: then it
/// goes back as soon as it is. When nothing floats, it says why to the
/// `orbitFloat` handler, for Orbit's log.
pub(crate) const WEBKIT_FLOAT: &str = concat!(
    r#"(() => {
  const why = reason => window.webkit?.messageHandlers?.orbitFloat?.postMessage(String(reason));
  const videos = [...document.querySelectorAll('video')];
  // Floating already, by the standard API or WebKit's own: that one is the
  // user's or the page's, and is left to them.
  if (document.pictureInPictureElement) return;
  if (videos.some(video => video.webkitPresentationMode === 'picture-in-picture')) return;
  const video = videos.find(video =>
    !video.paused && !video.ended && !video.muted && video.volume > 0);
  if (!video) {
    if (!videos.length) return why('no video on the page');
    return why('no video playing with sound: ' + videos.slice(0, 3).map(video =>
      `paused=${video.paused} ended=${video.ended} muted=${video.muted} ` +
      `volume=${video.volume} ready=${video.readyState}`).join('; '));
  }
  const ours = true;
"#,
    WEBKIT_ENTER!(),
    r#"})()"#
);

/// The Picture in Picture command, on a WebKit page: puts back whatever of
/// the page floats, or else floats the video that is playing, or failing
/// that the largest. In our own world, as [`WEBKIT_FLOAT`] is, and saying
/// why when nothing floats.
pub(crate) const WEBKIT_TOGGLE: &str = concat!(
    r#"(() => {
  const why = reason => window.webkit?.messageHandlers?.orbitFloat?.postMessage(String(reason));
  const videos = [...document.querySelectorAll('video')];
  if (document.pictureInPictureElement) {
    document.exitPictureInPicture().catch(() => {});
    return;
  }
  const up = videos.find(video => video.webkitPresentationMode === 'picture-in-picture');
  if (up) {
    up.webkitSetPresentationMode('inline');
    return;
  }
  const area = video => video.clientWidth * video.clientHeight;
  const playing = video => (video.paused || video.ended ? 0 : 1);
  const video = videos
    .filter(video => video.readyState > 0)
    .sort((a, b) => playing(b) - playing(a) || area(b) - area(a))[0];
  if (!video) {
    return why(videos.length ? 'no video with anything loaded' : 'no video on the page');
  }
  // The user's own: it stays up when they come back to the tab.
  const ours = false;
"#,
    WEBKIT_ENTER!(),
    r#"})()"#
);

/// Puts back a WebKit page's video if [`WEBKIT_FLOAT`] floated it, and leaves
/// one the user or the page floated where it is. One still on its way up is
/// marked to come back the moment it is.
pub(crate) const WEBKIT_UNFLOAT: &str = r#"(() => {
  for (const video of document.querySelectorAll('video')) {
    if (!video.orbitFloated) continue;
    if (document.pictureInPictureElement === video) {
      delete video.orbitFloated;
      document.exitPictureInPicture().catch(() => {});
    } else if (video.webkitPresentationMode === 'picture-in-picture') {
      delete video.orbitFloated;
      video.webkitSetPresentationMode('inline');
    } else {
      video.orbitLand = true;
    }
  }
})()"#;

/// `orbit_media_*(browser_id) -> 0 or 1`, as embedder_media.h has them.
type Call = unsafe extern "C" fn(c_int) -> c_int;

struct Calls {
    can_float: Call,
    float: Call,
    unfloat: Call,
}

static CALLS: OnceLock<Calls> = OnceLock::new();

/// Finds the functions in the CEF in `framework`. Call on the main thread,
/// once CEF is initialized.
pub(crate) fn connect(framework: &Path) {
    let find = |name| super::passwords::symbol(framework, name);
    let (Some(can_float), Some(float), Some(unfloat)) = (
        find(c"orbit_media_can_float"),
        find(c"orbit_media_float"),
        find(c"orbit_media_unfloat"),
    ) else {
        log::info!("this CEF cannot float videos by itself");
        return;
    };
    // SAFETY: these are the functions of those names, declared as the
    // patch's header has them.
    let calls = unsafe {
        Calls {
            can_float: std::mem::transmute::<*mut std::ffi::c_void, Call>(can_float),
            float: std::mem::transmute::<*mut std::ffi::c_void, Call>(float),
            unfloat: std::mem::transmute::<*mut std::ffi::c_void, Call>(unfloat),
        }
    };
    let _ = CALLS.set(calls);
}

/// Whether the CEF in use floats videos by itself.
pub(crate) fn connected() -> bool {
    CALLS.get().is_some()
}

fn call(browser: i32, pick: impl Fn(&Calls) -> Call) -> bool {
    match CALLS.get() {
        // SAFETY: on the main thread, which is CEF's UI thread here, with a
        // browser id the function looks up and may not find.
        Some(calls) if browser != 0 => (unsafe { pick(calls)(browser) }) == 1,
        _ => false,
    }
}

pub(crate) fn can_float(browser: i32) -> bool {
    call(browser, |calls| calls.can_float)
}

pub(crate) fn float(browser: i32) -> bool {
    call(browser, |calls| calls.float)
}

pub(crate) fn unfloat(browser: i32) -> bool {
    call(browser, |calls| calls.unfloat)
}
