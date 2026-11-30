//! The CEF-side callbacks.
//!
//! cef-rs's `wrap_*!` macros define a handler as "a struct with fields, plus
//! overrides of the trait's default methods". The fields have to be `Clone`, so
//! shared state is passed around as `Rc<Shared>`.

// `wrap_client!` makes a constructor that takes every handler.
#![allow(clippy::too_many_arguments)]

use std::rc::Rc;

use cef::{rc::Rc as _, *};
use core_foundation::base::TCFType;
use core_video::pixel_buffer::CVPixelBuffer;
use gpui::{px, size, Bounds, CursorStyle, RenderImage};

use super::shared::{Frame as SharedFrame, Shared};

/// Settings carried by `cef::App`.
#[derive(Clone)]
pub(crate) struct AppConfig {
    pub(crate) remote_debugging_port: Option<u16>,
    pub(crate) log_to_stderr: bool,
    /// See [`crate::RuntimeOptions::extensions_enabled`].
    pub(crate) extensions_enabled: bool,
    pub(crate) extensions: Vec<std::path::PathBuf>,
    pub(crate) use_keychain: bool,
    pub(crate) spellcheck_languages: Vec<String>,
    /// With [`crate::RuntimeOptions::ignore_command_line`], the addresses the
    /// process was started with, put back once CEF has cleared the rest so
    /// that a second launch still hands them to the copy already running.
    pub(crate) plain_arguments: Option<Vec<String>>,
}

wrap_app! {
    pub(crate) struct GpuiCefApp {
        config: AppConfig,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(command_line) = command_line else {
                return;
            };

            // Off-screen rendering: keep CEF from creating windows of its own.
            command_line.append_switch(Some(&"no-startup-window".into()));
            command_line.append_switch(Some(&"noerrdialogs".into()));
            command_line.append_switch(Some(&"hide-crash-restore-bubble".into()));
            // Avoids the macOS Keychain prompt. Only meaningful in development:
            // cookies are then protected by a fixed key.
            if !self.config.use_keychain {
                command_line.append_switch(Some(&"use-mock-keychain".into()));
            }
            if !self.config.spellcheck_languages.is_empty() {
                command_line.append_switch_with_value(
                    Some(&"override-spell-check-lang".into()),
                    Some(&self.config.spellcheck_languages.join(",").as_str().into()),
                );
            }

            // An escape hatch for when the child processes will not start. Not
            // for everyday use: turning the sandbox off removes Chromium's
            // process isolation.
            // Both only with `RuntimeOptions::dev_switches`.
            if super::dev_switch("GPUI_CEF_NO_SANDBOX") {
                command_line.append_switch(Some(&"no-sandbox".into()));
            }

            // Development: a synthetic camera and microphone, so calls can be
            // tried without real devices or the OS asking for them.
            if super::dev_switch("GPUI_CEF_FAKE_MEDIA") {
                command_line.append_switch(Some(&"use-fake-device-for-media-stream".into()));
            }

            if self.config.log_to_stderr {
                command_line.append_switch(Some(&"enable-logging=stderr".into()));
            }

            let browser_process = process_type.is_none_or(|kind| kind.to_string().is_empty());
            if let Some(arguments) = self.config.plain_arguments.as_ref().filter(|_| browser_process) {
                for argument in arguments {
                    command_line.append_argument(Some(&argument.as_str().into()));
                }
            }
            if self.config.extensions_enabled && browser_process {
                super::devtools_pipe::add_switches(command_line, &self.config.extensions);
            }

            // Chromium copies the whole app to a temporary folder at every
            // start, with a hard link to the app's executable in the copy, so
            // that an update replacing the app under a running Chrome leaves
            // something for it to start helpers from. Nothing here replaces
            // the app while it runs, and the copy costs the next start: a
            // new link to the executable makes macOS check it again before
            // it lets it run, which takes about 180 ms. The copies were also
            // never taken away, since that is done on a way out the app does
            // not take. This comes after everything above that switches a
            // feature off, and adds to what they asked for.
            if browser_process {
                super::devtools_pipe::disable_feature(command_line, "MacAppCodeSignClone");

                // A site that asks for a name and password over HTTP: without
                // this switch Chromium answers with Chrome's own sign-in
                // sheet, which hangs off a Chrome window our tabs do not
                // have, so from Chromium 158 the request is refused at once
                // (ERR_INVALID_AUTH_CREDENTIALS). With it CEF asks
                // `RequestHandler::get_auth_credentials`, where ours is.
                command_line.append_switch(Some(&"disable-chrome-login-prompt".into()));

                // From Chromium 158 a page may only go full screen while its
                // view has the keyboard focus. Here the window keeps it and
                // hands the keys on, so the page's view never has it and
                // every request was refused ("not granted"). Going full
                // screen is the application's to do in any case (see
                // `on_fullscreen_mode_change`), and it names the site.
                super::devtools_pipe::disable_feature(
                    command_line,
                    "SuppressFullscreenFromUnfocusedView",
                );

                // "Sign in with Google" through FedCM (Google One Tap, as on
                // claude.ai's login page): Chromium shows the account chooser
                // as Chrome's own dialog, which hangs off a Chrome window our
                // tabs do not have, and it dereferences null in
                // `IdentityDialogController::TrySetAccountView` and takes the
                // whole browser down. With FedCM off the page has no
                // `IdentityCredential` and a request for one is refused
                // (NotSupportedError), so a site has to use its other way in,
                // such as Google's own popup or redirect.
                super::devtools_pipe::disable_feature(command_line, "FedCm");
            }
            if let Some(port) = self.config.remote_debugging_port {
                command_line.append_switch_with_value(
                    Some(&"remote-debugging-port".into()),
                    Some(&port.to_string().as_str().into()),
                );
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(GpuiCefBrowserProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    pub(crate) struct GpuiCefBrowserProcessHandler;

    impl BrowserProcessHandler {
        /// With `external_message_pump` enabled, CEF uses this to say when it
        /// would like `do_message_loop_work()` to be called. May be called on
        /// any thread.
        ///
        /// [`super::pump`] ticks at 60Hz regardless; this pulls the next tick
        /// forward, so a frame CEF has finished is handed over right away
        /// rather than up to 16ms later.
        fn on_schedule_message_pump_work(&self, delay_ms: i64) {
            super::pump::schedule(delay_ms.max(0) as f64 / 1000.);
        }

        /// Orbit was launched again while running. Left to its default, CEF
        /// opens a plain Chrome-style window of its own.
        fn on_already_running_app_relaunch(
            &self,
            command_line: Option<&mut CommandLine>,
            _current_directory: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            let mut arguments = CefStringList::new();
            if let Some(command_line) = command_line {
                command_line.arguments(Some(&mut arguments));
            }
            super::pump::post(crate::RuntimeEvent::Relaunched(strings(&arguments)));
            1
        }
    }
}

/// The render handler proper. It only stashes frames in `Shared`; gpui does the
/// actual drawing.
#[derive(Clone)]
pub(crate) struct RenderState {
    pub(crate) shared: Rc<Shared>,
}

wrap_render_handler! {
    pub(crate) struct GpuiCefRenderHandler {
        state: RenderState,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let Some(rect) = rect else { return };
            let size = self.state.shared.reported_size();
            // CEF does not accept a zero-sized view.
            rect.x = 0;
            rect.y = 0;
            rect.width = (f32::from(size.width).round() as i32).max(1);
            rect.height = (f32::from(size.height).round() as i32).max(1);
            log::trace!(target: "perf", "view_rect {}x{}", rect.width, rect.height);
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else {
                return 0;
            };
            screen_info.device_scale_factor = self.state.shared.scale_factor();
            1
        }

        /// Where the text being composed sits on screen. macOS needs this to put
        /// the IME candidate window next to the caret rather than in the corner.
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            super::input_trace(format_args!(
                "CEF composition range changed selected={selected_range:?} bounds={}",
                character_bounds.map_or(0, <[Rect]>::len)
            ));
            let bounds = character_bounds
                .unwrap_or_default()
                .iter()
                .map(|rect| Bounds {
                    origin: gpui::point(px(rect.x as f32), px(rect.y as f32)),
                    size: size(px(rect.width as f32), px(rect.height as f32)),
                })
                .collect();
            self.state.shared.set_composition_bounds(bounds);
        }

        /// Whether the popup layer — a `<select>` dropdown and the like — is on
        /// screen. CEF draws it as a separate layer, so it has to be composited
        /// over the page rather than ignored.
        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            self.state.shared.set_popup_visible(show != 0);
        }

        /// Where the popup goes, in the webview's own coordinate space.
        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            let Some(rect) = rect else { return };
            self.state.shared.set_popup_rect(Bounds {
                origin: gpui::point(px(rect.x as f32), px(rect.y as f32)),
                size: size(px(rect.width as f32), px(rect.height as f32)),
            });
        }

        /// The GPU path: take the shared IOSurface CEF drew into and wrap it in a
        /// `CVPixelBuffer`, ready for gpui's `surface()`. No pixels are copied.
        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            let Some(info) = info else { return };
            if info.shared_texture_io_surface.is_null() {
                return;
            }

            // The IOSurface CEF hands over is only guaranteed for the duration of
            // the call, and CEF recycles it from a small pool, so it is copied
            // into one of ours before returning (see `copy`). Holding CEF's own
            // surface instead drains that pool, and CEF stops painting.
            //
            // core-video's CVPixelBuffer::from_io_surface takes the io-surface
            // crate's type, so the deprecation warning is tolerated right here
            // (there is no path through objc2-io-surface).
            #[allow(deprecated)]
            let surface = unsafe {
                io_surface::IOSurface::wrap_under_get_rule(
                    info.shared_texture_io_surface as io_surface::IOSurfaceRef,
                )
            };

            log::debug!(
                target: "perf",
                "on_accelerated_paint {}x{}",
                info.extra.coded_size.width,
                info.extra.coded_size.height
            );
            let copied = CVPixelBuffer::from_io_surface(&surface, None)
                .map_err(|status| format!("CVPixelBufferCreateWithIOSurface failed: {status}"))
                .and_then(|source| self.state.shared.copy_accelerated_frame(&source));
            match copied {
                Ok(buffer) => {
                    if type_ != PaintElementType::POPUP {
                        self.state
                            .shared
                            .frame_arrived(buffer.get_width(), buffer.get_height());
                    }
                    let frame = SharedFrame::Accelerated(buffer);
                    if type_ == PaintElementType::POPUP {
                        self.state.shared.put_popup_frame(frame);
                    } else {
                        self.state.shared.put_frame(frame);
                    }
                }
                Err(error) => log::error!("dropping an accelerated frame: {error}"),
            }
        }

        /// The CPU path, for when shared textures are unavailable. Copies BGRA
        /// pixels every frame, so it is slower than the accelerated one.
        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }

            let started = std::time::Instant::now();
            let len = width as usize * height as usize * 4;
            let pixels = unsafe { std::slice::from_raw_parts(buffer, len) }.to_vec();
            log::debug!(target: "perf", "on_paint {width}x{height} copy={:?}", started.elapsed());

            if type_ != PaintElementType::POPUP {
                self.state
                    .shared
                    .frame_arrived(width as usize, height as usize);
                // The page's background, from the middle of its right edge: what
                // a window growing wider would most likely reveal next.
                let (w, h) = (width as usize, height as usize);
                let at = ((h / 2) * w + (w - 1)) * 4;
                let [b, g, r] = [pixels[at], pixels[at + 1], pixels[at + 2]];
                self.state
                    .shared
                    .set_backdrop(u32::from_be_bytes([0, r, g, b]));
            }

            // gpui's textures expect BGRA, which is exactly what CEF produces.
            let Some(image) = image::ImageBuffer::from_raw(width as u32, height as u32, pixels)
            else {
                return;
            };
            let frame = SharedFrame::Cpu(std::sync::Arc::new(RenderImage::new(vec![
                image::Frame::new(image),
            ])));
            if type_ == PaintElementType::POPUP {
                self.state.shared.put_popup_frame(frame);
            } else {
                self.state.shared.put_frame(frame);
            }
        }
    }
}

wrap_download_image_callback! {
    pub(crate) struct FaviconDownload {
        shared: Rc<Shared>,
        ticket: u64,
    }

    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            _http_status_code: ::std::os::raw::c_int,
            image: Option<&mut Image>,
        ) {
            let icon = image.and_then(|image| favicon_image(image));
            log::debug!(
                "favicon download finished: status={_http_status_code} decoded={}",
                icon.is_some()
            );
            self.shared.set_favicon(self.ticket, icon);
        }
    }
}

/// The entries of a string list.
///
/// Reads through CEF's C API on purpose: cef-rs's `CefStringList::clone()`
/// copies the opaque list handle by value, so a clone of a borrowed list
/// always reads as empty.
pub(crate) fn strings(list: &CefStringList) -> Vec<String> {
    let raw: *const cef::sys::_cef_string_list_t = list.into();
    if raw.is_null() {
        return Vec::new();
    }
    let raw = raw.cast_mut();
    // SAFETY: `raw` is alive for this call, as whoever lent the list holds on
    // to it. `value` receives an owned copy, which is freed after reading.
    unsafe {
        (0..cef::sys::cef_string_list_size(raw))
            .filter_map(|index| {
                let mut value = std::mem::zeroed();
                if cef::sys::cef_string_list_value(raw, index, &mut value) == 0 {
                    return None;
                }
                let text = CefStringUtf16::from(std::ptr::from_ref(&value)).to_string();
                cef::sys::cef_string_utf16_clear(&mut value);
                Some(text)
            })
            .collect()
    }
}

/// Converts a CEF image to a gpui one, picking the Retina representation when
/// there is one. gpui's images are BGRA with straight alpha.
fn favicon_image(image: &Image) -> Option<std::sync::Arc<RenderImage>> {
    let (mut width, mut height) = (0, 0);
    let bitmap = image.as_bitmap(
        2.,
        ColorType::BGRA_8888,
        AlphaType::POSTMULTIPLIED,
        Some(&mut width),
        Some(&mut height),
    )?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let mut pixels = vec![0u8; bitmap.size()];
    bitmap.data(Some(&mut pixels), 0);
    let buffer = image::ImageBuffer::from_raw(width as u32, height as u32, pixels)?;
    Some(std::sync::Arc::new(RenderImage::new(vec![
        image::Frame::new(buffer),
    ])))
}

/// Picks up title and URL changes.
#[derive(Clone)]
pub(crate) struct DisplayState {
    pub(crate) shared: Rc<Shared>,
    pub(crate) media: Rc<super::media::MediaState>,
}

wrap_display_handler! {
    pub(crate) struct GpuiCefDisplayHandler {
        state: DisplayState,
    }

    impl DisplayHandler {
        /// The page started or stopped capturing the camera or microphone.
        fn on_media_access_change(
            &self,
            _browser: Option<&mut Browser>,
            has_video_access: ::std::os::raw::c_int,
            has_audio_access: ::std::os::raw::c_int,
        ) {
            self.state.media.set_access(crate::MediaAccess {
                camera: has_video_access != 0,
                microphone: has_audio_access != 0,
            });
        }

        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            if let Some(title) = title {
                self.state.shared.set_title(title.to_string());
            }
        }

        /// In Alloy style going fullscreen is the application's to do: the
        /// page only fills the view it has.
        fn on_fullscreen_mode_change(
            &self,
            _browser: Option<&mut Browser>,
            fullscreen: ::std::os::raw::c_int,
        ) {
            self.state
                .shared
                .push_event(crate::WebviewEvent::Fullscreen(fullscreen != 0));
        }

        fn on_status_message(&self, _browser: Option<&mut Browser>, value: Option<&CefString>) {
            self.state.shared.push_event(crate::WebviewEvent::StatusText(
                value.map(|value| value.to_string()).unwrap_or_default(),
            ));
        }

        /// The page's icon list changed: download the first candidate, decoded
        /// and sized for a tab. Chromium includes `/favicon.ico` when the page
        /// declares nothing.
        fn on_favicon_urlchange(
            &self,
            browser: Option<&mut Browser>,
            icon_urls: Option<&mut CefStringList>,
        ) {
            let ticket = self.state.shared.next_favicon_request();
            let url = icon_urls.and_then(|urls| strings(urls).into_iter().next());
            log::debug!("favicon candidates changed, first: {url:?}");
            let (Some(url), Some(host)) = (url, browser.and_then(|browser| browser.host())) else {
                self.state.shared.set_favicon(ticket, None);
                return;
            };
            let mut callback = FaviconDownload::new(self.state.shared.clone(), ticket);
            // 32px covers a 16pt icon on a Retina display.
            host.download_image(Some(&url.as_str().into()), 1, 32, 0, Some(&mut callback));
        }

        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            url: Option<&CefString>,
        ) {
            // Every frame reports here, and an iframe's address is not the
            // page's: applications go by this to tell which site they serve.
            if !frame.is_some_and(|frame| frame.is_main() != 0) {
                return;
            }
            if let Some(url) = url {
                self.state.shared.set_url(url.to_string());
            }
        }

        /// A console line carrying [`crate::MESSAGE_PREFIX`] is a message for
        /// the application: it is queued for the pump and kept off the console.
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: cef::LogSeverity,
            message: Option<&CefString>,
            source: Option<&CefString>,
            _line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(message) = message.map(|message| message.to_string()) else {
                return 0;
            };
            let source = source.map(|source| source.to_string()).unwrap_or_default();
            let required = self.state.shared.message_source();
            let page = self.state.shared.url();
            match crate::trusted_payload(&message, &source, &page, required.as_deref()) {
                // The page has painted: it can be seen now. Not a message
                // for the application. See `Shared::veil`.
                Some(crate::FIRST_PAINT) => {
                    self.state.shared.lift_veil(std::time::Duration::ZERO);
                    1
                }
                Some(payload) => {
                    self.state.shared.push_message(payload.to_string());
                    1
                }
                None => {
                    if crate::message_payload(&message).is_some() {
                        log::warn!("ignored a message from a page other than the one expected");
                        log::debug!("it came from {source}, not {required:?}");
                    }
                    0
                }
            }
        }

        /// Off-screen rendering means CEF never touches the real cursor, so the
        /// page's choice is forwarded to gpui instead.
        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: *mut u8,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            self.state.shared.set_cursor(cursor_style(type_));
            // Returning 1 tells CEF the cursor has been dealt with.
            1
        }
    }
}

/// Maps CEF's cursor kinds onto the closest thing gpui can show.
fn cursor_style(cursor: CursorType) -> CursorStyle {
    match cursor {
        CursorType::HAND => CursorStyle::PointingHand,
        CursorType::IBEAM => CursorStyle::IBeam,
        CursorType::VERTICALTEXT => CursorStyle::IBeamCursorForVerticalLayout,
        CursorType::CROSS | CursorType::CELL => CursorStyle::Crosshair,
        CursorType::MOVE | CursorType::MIDDLEPANNING => CursorStyle::ClosedHand,
        CursorType::GRAB => CursorStyle::OpenHand,
        CursorType::GRABBING => CursorStyle::ClosedHand,
        CursorType::CONTEXTMENU => CursorStyle::ContextualMenu,
        CursorType::ALIAS | CursorType::DND_LINK => CursorStyle::DragLink,
        CursorType::COPY | CursorType::DND_COPY => CursorStyle::DragCopy,
        CursorType::NOTALLOWED | CursorType::NODROP | CursorType::DND_NONE => {
            CursorStyle::OperationNotAllowed
        }
        // gpui has no hidden cursor; the arrow is the least surprising stand-in.
        CursorType::NONE => CursorStyle::Arrow,
        CursorType::EASTRESIZE | CursorType::WESTRESIZE => CursorStyle::ResizeLeftRight,
        CursorType::NORTHRESIZE | CursorType::SOUTHRESIZE => CursorStyle::ResizeUpDown,
        CursorType::EASTWESTRESIZE => CursorStyle::ResizeLeftRight,
        CursorType::NORTHSOUTHRESIZE => CursorStyle::ResizeUpDown,
        CursorType::NORTHEASTRESIZE | CursorType::SOUTHWESTRESIZE => {
            CursorStyle::ResizeUpRightDownLeft
        }
        CursorType::NORTHWESTRESIZE | CursorType::SOUTHEASTRESIZE => {
            CursorStyle::ResizeUpLeftDownRight
        }
        CursorType::NORTHEASTSOUTHWESTRESIZE => CursorStyle::ResizeUpRightDownLeft,
        CursorType::NORTHWESTSOUTHEASTRESIZE => CursorStyle::ResizeUpLeftDownRight,
        CursorType::COLUMNRESIZE => CursorStyle::ResizeColumn,
        CursorType::ROWRESIZE => CursorStyle::ResizeRow,
        // WAIT, PROGRESS, HELP, ZOOMIN/OUT and the panning cursors have no gpui
        // equivalent; the arrow is the least surprising fallback.
        _ => CursorStyle::Arrow,
    }
}

/// Picks up load progress and whether history navigation is possible.
#[derive(Clone)]
pub(crate) struct LoadState {
    pub(crate) shared: Rc<Shared>,
    pub(crate) page: Rc<super::page::PageState>,
}

wrap_load_handler! {
    pub(crate) struct GpuiCefLoadHandler {
        state: LoadState,
    }

    impl LoadHandler {
        /// A new document is in. A sign-in asked before this was for one the
        /// tab has left behind: a main-frame load asks before it commits.
        fn on_load_start(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            _transition_type: TransitionType,
        ) {
            let Some(frame) = frame.filter(|frame| frame.is_main() != 0) else {
                return;
            };
            self.state.page.cancel_sign_ins();
            // A new page's first document is in. A web page says when it has
            // painted, and is waited for that long at most; any other has no
            // script of ours to say so, and is shown as good as at once.
            let url = cef::CefStringUtf16::from(&frame.url()).to_string();
            let web = url.starts_with("http://") || url.starts_with("https://");
            self.state.shared.lift_veil(if web {
                super::VEIL_FOR_PAINT
            } else {
                super::VEIL_NO_SCRIPT
            });
        }

        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            self.state.shared.set_load_state(
                is_loading != 0,
                can_go_back != 0,
                can_go_forward != 0,
            );
            // Done loading, or failed: nothing more to wait for.
            if is_loading == 0 {
                self.state.shared.lift_veil(std::time::Duration::ZERO);
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            // ERR_ABORTED just means another navigation replaced this one.
            if error_code == Errorcode::from(cef::sys::cef_errorcode_t::ERR_ABORTED) {
                return;
            }
            if frame.is_some_and(|frame| frame.is_main() != 0) {
                self.state.shared.set_broken(true);
            }
            // The address is what someone browsed, so only at debug level:
            // the log at info is what testers send us.
            log::warn!(
                "failed to load a page: {} ({:?})",
                error_text.map(|text| text.to_string()).unwrap_or_default(),
                error_code,
            );
            log::debug!(
                "the page that failed was {}",
                failed_url.map(|url| url.to_string()).unwrap_or_default()
            );
        }
    }
}

/// Windowed mode: keys go to CEF's own view, so browser shortcuts (Cmd-T and
/// friends) have to be picked out here, before the page sees them, and handed
/// to gpui. Everything else, Cmd-C and Cmd-V included, stays with the page.
#[derive(Clone)]
pub(crate) struct KeyboardState {
    pub(crate) shared: Rc<Shared>,
}

wrap_keyboard_handler! {
    pub(crate) struct GpuiCefKeyboardHandler {
        state: KeyboardState,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Browser>,
            event: Option<&KeyEvent>,
            _os_event: *mut u8,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let Some(event) = event else { return 0 };
            // GPUI_CEF_INPUT_TRACE: each key event as Chromium has it, before
            // the page does.
            super::input_trace(format_args!(
                "chromium key type={:?} vk={:#x} native={} char={:#x} unmodified={:#x} modifiers={:#x} system={} editable={}",
                event.type_,
                event.windows_key_code,
                event.native_key_code,
                event.character,
                event.unmodified_character,
                event.modifiers,
                event.is_system_key,
                event.focus_on_editable_field,
            ));
            if event.type_ != KeyEventType::RAWKEYDOWN {
                return 0;
            }
            // Alloy pages have no way out of fullscreen of their own.
            if super::input::is_plain_escape(event.modifiers, event.windows_key_code) {
                let host = browser.and_then(|browser| browser.host());
                if let Some(host) = host.filter(|host| host.is_fullscreen() != 0) {
                    host.exit_fullscreen(1);
                    return 1;
                }
            }
            match super::input::shortcut_candidates(event.modifiers, event.windows_key_code)
                .into_iter()
                .find(|keystroke| self.state.shared.is_reserved_shortcut(keystroke))
            {
                Some(keystroke) => {
                    self.state.shared.push_shortcut(keystroke);
                    super::pump::schedule(0.);
                    1
                }
                None => {
                    // The page gets it. In a field, that is the user typing,
                    // which is what some keys were only held back until.
                    if event.focus_on_editable_field != 0
                        && !super::input::is_modifier_key(event.windows_key_code)
                    {
                        super::shared::typed_into_a_page();
                    }
                    0
                }
            }
        }
    }
}

/// Windowed mode: tells gpui when a click moves the keyboard into the page.
#[derive(Clone)]
pub(crate) struct FocusState {
    pub(crate) shared: Rc<Shared>,
}

wrap_focus_handler! {
    pub(crate) struct GpuiCefFocusHandler {
        state: FocusState,
    }

    impl FocusHandler {
        fn on_got_focus(&self, _browser: Option<&mut Browser>) {
            self.state.shared.set_page_got_focus();
            super::pump::schedule(0.);
        }
    }
}

// Hears the answer to the DevTools question every page is asked: what its
// target id is (see `Webview::target_id`). Answers to anything asked later,
// such as `Webview::eval_as_user`, come here too and are let go.
wrap_dev_tools_message_observer! {
    pub(crate) struct GpuiCefTargetObserver {
        shared: Rc<Shared>,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            _message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            let target = result
                .filter(|_| success != 0)
                .and_then(|result| serde_json::from_slice::<serde_json::Value>(result).ok())
                .and_then(|result| result["targetInfo"]["targetId"].as_str().map(str::to_string));
            match target {
                Some(target) => self.shared.set_target_id(target),
                None if self.shared.target_id().is_none() => {
                    log::warn!("a page did not say its DevTools target")
                }
                None => {}
            }
        }
    }
}

/// Browsers that exist, from `on_after_created` to `on_before_close`. Quitting
/// waits for this to reach zero before shutting CEF down.
static LIVE_BROWSERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn live_browsers() -> usize {
    LIVE_BROWSERS.load(std::sync::atomic::Ordering::SeqCst)
}

wrap_life_span_handler! {
    pub(crate) struct GpuiCefLifeSpanHandler {
        shared: Rc<Shared>,
    }

    impl LifeSpanHandler {
        /// Lets a page open a window, as a browser of ours rather than CEF's
        /// own bare one. It stays a real popup so `window.opener` survives,
        /// which sign-in windows depend on; the application is told once it
        /// exists, and gives it a tab (see `Webview::adopt`).
        ///
        /// Off-screen there is no view to put it in, so the address is
        /// opened as an ordinary tab instead, without an opener.
        ///
        /// A window nobody asked for by clicking is refused, as Chrome does:
        /// otherwise any page can bury the screen in them. That goes for an
        /// address for another app too, and one is reported as coming from
        /// the frame that opened it: an ad's frame must not ask, or use an
        /// answer given, in the name of the page around it.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut cef::Frame>,
            popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let url = target_url.map(|url| url.to_string()).unwrap_or_default();
            if user_gesture == 0 {
                self.shared.push_event(crate::WebviewEvent::PopupBlocked(url));
                return 1;
            }
            // A `mailto:` link with `target=_blank` would leave an empty tab.
            if !crate::is_browser_url(&url) {
                self.shared.push_event(crate::WebviewEvent::ExternalUrl {
                    url,
                    frame_url: super::page::frame_url(frame.as_deref()),
                    user_gesture: true,
                    // Not knowing which frame asked, it counts as one inside.
                    main_frame: frame.is_some_and(|frame| frame.is_main() != 0),
                });
                return 1;
            }
            let disposition = super::page::popup_disposition(target_disposition);
            let size = popup_features
                .filter(|features| features.width_set != 0 && features.height_set != 0)
                .map(|features| (features.width, features.height));
            let parent = self.shared.native_parent_view();
            let (Some(parent), Some(window_info), Some(client)) = (parent, window_info, client)
            else {
                self.shared
                    .push_event(crate::WebviewEvent::OpenUrl { url, disposition });
                return 1;
            };
            let popup = super::PopupSeed::prepare(&self.shared, popup_id, url, disposition, size);
            window_info.parent_view = parent.cast();
            window_info.runtime_style = cef::RuntimeStyle::ALLOY;
            window_info.bounds = cef::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            };
            *client = Some(popup.client());
            0
        }

        /// The state set aside for a popup keeps itself alive until it is
        /// taken, and this one never will be.
        fn on_before_popup_aborted(
            &self,
            _browser: Option<&mut Browser>,
            popup_id: ::std::os::raw::c_int,
        ) {
            self.shared.abort_popup(popup_id);
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            LIVE_BROWSERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(browser) = browser {
                super::popup_created(&self.shared, browser);
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            LIVE_BROWSERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            super::pump::schedule(0.);
        }

        /// The app owns the window, and closing a browser closes a tab, not
        /// the window. Left to its default, CEF answers a closing windowed
        /// browser by closing its top-level window, which here is the whole
        /// browser: one closed tab would quit the app. So a windowed browser
        /// is finished off by taking its view away, which is what CEF waits
        /// for: until then the page goes on running. Off-screen ones have no
        /// window to worry about, and close the usual way.
        ///
        /// The page can also ask to be closed, with `window.close()` or by
        /// passing its `beforeunload`: the application decides that. Its
        /// answer comes back here by dropping the webview.
        ///
        /// A windowed browser can get here with no view of ours around its
        /// own: wrapping it failed, or this is a second close and the first
        /// already took the wrapper (its view is still in the window until
        /// the pump's next tick). Returning 0 for it would still close the
        /// whole window, so its own view is taken out instead, which is what
        /// CEF asks of a 1: to finish the close by taking the view out of
        /// the hierarchy.
        fn do_close(&self, browser: Option<&mut Browser>) -> ::std::os::raw::c_int {
            if !self.shared.is_closing() {
                self.shared.push_event(crate::WebviewEvent::CloseRequested);
                return 1;
            }
            if let Some(view) = self.shared.take_native_view() {
                super::pump::dispose(view);
                return 1;
            }
            let host = browser.and_then(|browser| browser.host());
            let Some(host) = host.filter(|host| host.is_window_rendering_disabled() == 0) else {
                // Off-screen: no window, and 0 has CEF destroy the browser.
                return 0;
            };
            match super::native::LooseView::hold(host.window_handle()) {
                Some(view) => {
                    super::pump::dispose_loose(view);
                    1
                }
                // No view at all, so no window CEF could close either.
                None => {
                    log::warn!("a windowed browser closed with no view");
                    0
                }
            }
        }
    }
}

/// What a browser's [`GpuiCefClient`] hands to CEF.
#[derive(Clone)]
pub(crate) struct ClientHandlers {
    render: RenderHandler,
    display: DisplayHandler,
    load: LoadHandler,
    keyboard: KeyboardHandler,
    focus: FocusHandler,
    life_span: LifeSpanHandler,
    permission: PermissionHandler,
    request: RequestHandler,
    jsdialog: JsdialogHandler,
    context_menu: ContextMenuHandler,
    download: DownloadHandler,
    find: FindHandler,
}

wrap_client! {
    pub(crate) struct GpuiCefClient {
        handlers: ClientHandlers,
    }

    impl Client {
        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(self.handlers.permission.clone())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.handlers.request.clone())
        }

        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(self.handlers.jsdialog.clone())
        }

        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(self.handlers.context_menu.clone())
        }

        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(self.handlers.download.clone())
        }

        fn find_handler(&self) -> Option<FindHandler> {
            Some(self.handlers.find.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.handlers.life_span.clone())
        }

        fn keyboard_handler(&self) -> Option<KeyboardHandler> {
            Some(self.handlers.keyboard.clone())
        }

        fn focus_handler(&self) -> Option<FocusHandler> {
            Some(self.handlers.focus.clone())
        }

        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.handlers.render.clone())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.handlers.display.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.handlers.load.clone())
        }
    }
}

impl GpuiCefClient {
    pub(crate) fn build(
        shared: Rc<Shared>,
        media: Rc<super::media::MediaState>,
        page: Rc<super::page::PageState>,
    ) -> Client {
        Self::new(ClientHandlers {
            render: GpuiCefRenderHandler::new(RenderState {
                shared: shared.clone(),
            }),
            display: GpuiCefDisplayHandler::new(DisplayState {
                shared: shared.clone(),
                media: media.clone(),
            }),
            load: GpuiCefLoadHandler::new(LoadState {
                shared: shared.clone(),
                page: page.clone(),
            }),
            keyboard: GpuiCefKeyboardHandler::new(KeyboardState {
                shared: shared.clone(),
            }),
            focus: GpuiCefFocusHandler::new(FocusState {
                shared: shared.clone(),
            }),
            life_span: GpuiCefLifeSpanHandler::new(shared),
            permission: super::media::GpuiCefPermissionHandler::new(media),
            request: super::page::GpuiCefRequestHandler::new(page.clone()),
            jsdialog: super::page::GpuiCefDialogHandler::new(page.clone()),
            context_menu: super::page::GpuiCefContextMenuHandler::new(page.clone()),
            download: super::page::GpuiCefDownloadHandler::new(page.clone()),
            find: super::page::GpuiCefFindHandler::new(page),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_cursors_are_mapped() {
        assert_eq!(cursor_style(CursorType::HAND), CursorStyle::PointingHand);
        assert_eq!(cursor_style(CursorType::IBEAM), CursorStyle::IBeam);
        assert_eq!(cursor_style(CursorType::POINTER), CursorStyle::Arrow);
    }

    #[test]
    fn unmapped_cursors_fall_back_to_the_arrow() {
        // No gpui equivalent, and guessing would be worse than an arrow.
        assert_eq!(cursor_style(CursorType::WAIT), CursorStyle::Arrow);
        assert_eq!(cursor_style(CursorType::ZOOMIN), CursorStyle::Arrow);
    }

    #[test]
    fn opposite_resize_edges_share_a_cursor() {
        // Left and right edges look the same, as they do everywhere else on macOS.
        assert_eq!(
            cursor_style(CursorType::EASTRESIZE),
            cursor_style(CursorType::WESTRESIZE)
        );
        assert_eq!(
            cursor_style(CursorType::NORTHRESIZE),
            cursor_style(CursorType::SOUTHRESIZE)
        );
    }
}
