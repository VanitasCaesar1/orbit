//! Settings, in a window of their own.
//!
//! They were a page in a tab, and so in the way of the tabs they are about,
//! at whatever width the page area had. Now they are a small window that
//! comes up over the browser, as Arc's do: a title to hold it by, and under
//! it the same page as before (`extensions/settings.html`), which has the row
//! of tabs across its top. There is only ever one, brought forward when asked
//! for again.

use gpui::{
    div, point, prelude::*, px, rgb, rgba, size, App, Bounds, Context, DisplayId, Entity,
    Focusable, FontWeight, Global, MouseButton, Pixels, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowHandle, WindowOptions,
};
use gpui_cef::{EditCommand, Webview, WebviewEvent};

use super::{
    links::{frontmost_window, WindowStart},
    BrowserWindow,
};
use crate::{actions::*, style::*};

/// The strip above the page: the window's title, and where it is held to
/// be moved.
const TITLE_HEIGHT: f32 = 38.;
const SIZE: (f32, f32) = (760., 660.);
const MIN_SIZE: (f32, f32) = (560., 420.);

/// What the page is laid on, light and dark: `--page` in `page.css`, so the
/// title strip and the page read as one surface. Plain, whatever the color
/// of the space: on a color the small grey text of a setting's note is hard
/// to read.
const PAGE_LIGHT: u32 = 0xf6f6f6;
const PAGE_DARK: u32 = 0x1c1c1e;

/// The settings window, while there is one.
#[derive(Default)]
struct Open(Option<WindowHandle<SettingsWindow>>);
impl Global for Open {}

pub(super) struct SettingsWindow {
    page: Entity<Webview>,
    /// The page's own address, which it is brought back to if it leaves.
    url: String,
    _watching: [Subscription; 2],
}

/// Shows the settings, at `url`, over the window whose place is `around`.
pub(super) fn show(url: String, around: Option<(Bounds<Pixels>, Option<DisplayId>)>, cx: &mut App) {
    let open = cx.try_global::<Open>().and_then(|open| open.0);
    if let Some(open) = open {
        let there = open.update(cx, |this, window, cx| {
            window.activate_window();
            window.focus(&this.page.focus_handle(cx), cx);
        });
        if there.is_ok() {
            return;
        }
    }
    let window_size = size(px(SIZE.0), px(SIZE.1 + TITLE_HEIGHT));
    let bounds = match around {
        Some((around, _)) => Bounds::centered_at(around.center(), window_size),
        None => Bounds::centered(None, window_size, cx),
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: around.and_then(|(_, display)| display),
        titlebar: Some(TitlebarOptions {
            title: Some("Settings".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(13.), px(12.))),
        }),
        window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1 + TITLE_HEIGHT))),
        ..Default::default()
    };
    let opened = cx.open_window(options, move |window, cx| {
        let options = gpui_cef::WebviewOptions {
            corner_radius: 0.,
            ..BrowserWindow::page_options(&url)
        };
        let page = cx.new(|cx| Webview::new(window, cx, options));
        cx.new(|cx| SettingsWindow::new(page, url, window, cx))
    });
    match opened {
        Ok(handle) => cx.set_global(Open(Some(handle))),
        Err(error) => log::error!("could not open the settings window: {error}"),
    }
}

impl SettingsWindow {
    fn new(
        page: Entity<Webview>,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.focus(&page.focus_handle(cx), cx);
        Self {
            _watching: [
                cx.subscribe_in(&page, window, Self::on_page_event),
                cx.observe_in(&page, window, Self::on_page_changed),
            ],
            page,
            url,
        }
    }

    /// The settings stay the settings: a link in them that leads somewhere
    /// else opens there in the browser, and this window goes back to them.
    fn on_page_changed(&mut self, page: Entity<Webview>, _: &mut Window, cx: &mut Context<Self>) {
        let now = page.read(cx).url();
        let same_page = |a: &str, b: &str| {
            let file = |url: &str| url.split(['?', '#']).next().unwrap_or(url).to_string();
            file(a) == file(b)
        };
        if now.is_empty() || now == "about:blank" || same_page(&now, &self.url) {
            cx.notify();
            return;
        }
        page.read(cx).load_url(&self.url);
        cx.defer(move |cx| open_in_browser(now, cx));
    }

    fn on_page_event(
        &mut self,
        _: &Entity<Webview>,
        event: &WebviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            // Whatever a link wanted opened elsewhere opens in the browser.
            WebviewEvent::OpenUrl { url, .. } | WebviewEvent::PopupOpened { url, .. } => {
                if let WebviewEvent::PopupOpened { popup, .. } = event {
                    Webview::decline(*popup);
                }
                let url = url.clone();
                cx.defer(move |cx| open_in_browser(url, cx));
            }
            WebviewEvent::CloseRequested => window.remove_window(),
            _ => {}
        }
    }

    fn edit(&self, command: EditCommand, cx: &App) {
        self.page.read(cx).edit(command);
    }
}

/// Opens an address as a tab of the browser window in front, of the one that
/// was closed last if none is open, or else in a new window.
fn open_in_browser(url: String, cx: &mut App) {
    let Some(browser) = frontmost_window(cx).or_else(|| super::links::bring_back(cx)) else {
        crate::open_window(WindowStart::urls(vec![url]), cx);
        return;
    };
    browser
        .update(cx, |this, window, cx| {
            window.activate_window();
            this.show_page(url, window, cx);
        })
        .ok();
}

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let surface = if is_dark() { PAGE_DARK } else { PAGE_LIGHT };
        let title = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .h(px(TITLE_HEIGHT))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgba(colors().text_dim))
            .on_mouse_down(MouseButton::Left, window_drag_handle)
            .child("Settings");
        div()
            .id("settings-window")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(surface))
            .text_color(rgba(colors().text))
            .on_action(cx.listener(|_, _: &CloseTab, window, _| window.remove_window()))
            .on_action(cx.listener(|this, _: &Reload, _, cx| this.page.read(cx).reload()))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.edit(EditCommand::Undo, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.edit(EditCommand::Redo, cx)))
            .on_action(cx.listener(|this, _: &Cut, _, cx| this.edit(EditCommand::Cut, cx)))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.edit(EditCommand::Copy, cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.edit(EditCommand::Paste, cx)))
            .on_action(
                cx.listener(|this, _: &SelectAll, _, cx| this.edit(EditCommand::SelectAll, cx)),
            )
            .child(title)
            .child(div().flex_1().min_h_0().child(self.page.clone()))
    }
}
