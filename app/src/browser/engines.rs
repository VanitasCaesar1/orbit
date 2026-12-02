//! Which engine a tab's page is in: Chromium, or for streaming sites WebKit.
//!
//! Video under DRM does not play in Chromium here. Netflix and the like want
//! Widevine in a browser Google has signed, which takes a licence from
//! Google. WebKit, which every Mac has, plays them with FairPlay. So a tab on
//! such a site has a WebKit page (`gpui_cef::Engine::WebKit`), and gets a
//! Chromium one again when it goes anywhere else. It is the tab that stays:
//! its page is made anew in the other engine, at the address it was going
//! to, and its way back is lost with the old one.
//!
//! Signing in often leaves the site for a while: Spotify's accounts page,
//! "Continue with Google" or Apple, Amazon's own sign-in. A tab already in
//! WebKit stays there on those pages, or the sign-in would be made in
//! Chromium and the way back would land in a WebKit page without it, round
//! and round. Only going on to some other site takes it back to Chromium.
//!
//! A WebKit page has its own sign-ins and no extensions. A private window
//! has none: WebKit's store here is not a private one.

use gpui::{Context, Entity, Window};
use gpui_cef::{Engine, Webview};

use super::BrowserWindow;

/// The sites that open in WebKit: streaming services whose video is under
/// DRM. A site is its name and every name under it.
const STREAMING_SITES: &[&str] = &[
    "netflix.com",
    "disneyplus.com",
    "max.com",
    "hbomax.com",
    "primevideo.com",
    "hulu.com",
    "tv.apple.com",
    "music.apple.com",
    "open.spotify.com",
    "paramountplus.com",
    "peacocktv.com",
    "discoveryplus.com",
    "skyshowtime.com",
    "crunchyroll.com",
    "dazn.com",
    "viaplay.com",
    "viaplay.se",
    "tv4play.se",
];

/// Amazon's own shops, where Prime Video is under [`AMAZON_VIDEO`]. Only
/// that part of them is streaming: the rest is a shop like any other.
const AMAZON_SHOPS: &[&str] = &[
    "com", "co.uk", "de", "se", "fr", "it", "es", "nl", "pl", "ca", "com.au", "co.jp", "in",
    "com.br", "com.mx", "com.be", "com.tr", "ae", "sa", "sg",
];
/// Where Prime Video is in an Amazon shop.
const AMAZON_VIDEO: &str = "/gp/video";
/// Where an Amazon shop signs people in, Prime Video's people too.
const AMAZON_SIGN_IN: &str = "/ap/";

/// The sites a sign-in goes through on its way back to a streaming one:
/// accounts of the services themselves, and the big "Continue with" ones. A
/// site is its name and every name under it.
const SIGN_IN_SITES: &[&str] = &[
    "accounts.spotify.com",
    "challenge.spotify.com",
    "accounts.google.com",
    "accounts.youtube.com",
    "appleid.apple.com",
    "idmsa.apple.com",
    "account.apple.com",
];
/// The names a streaming service gives its sign-in pages, under its own
/// domain: `login.`, `auth.`, `accounts.` and the like.
const SIGN_IN_NAMES: &[&str] = &[
    "login", "auth", "account", "accounts", "signin", "sso", "id",
];
/// Facebook's own name, and where on it its sign-in and "Continue with
/// Facebook" pages are. The rest of Facebook is a site of its own.
const FACEBOOK: &str = "facebook.com";
const FACEBOOK_SIGN_IN: &[&str] = &[
    "/login",
    "/login.php",
    "/dialog/",
    "/checkpoint",
    "/two_step_verification",
];

/// The name of the machine in an address, in lower case (`www.netflix.com`),
/// and the path after it, without the query: `/browse`.
fn parts_of(url: &str) -> Option<(String, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    let path = after.split(['?', '#']).next().unwrap_or("");
    let name = authority.rsplit('@').next()?;
    let name = match name.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => name,
    };
    (!name.is_empty()).then(|| (name.to_ascii_lowercase(), path))
}

/// Whether `host` is `site` or a name under it.
fn is_under(host: &str, site: &str) -> bool {
    host == site
        || host
            .strip_suffix(site)
            .is_some_and(|under| under.ends_with('.'))
}

/// Whether `path` is `prefix`, or goes on from it into a deeper part.
fn path_is_in(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| prefix.ends_with('/') || rest.is_empty() || rest.starts_with('/'))
}

/// Whether `host` is one of Amazon's shops: `amazon.de`, `www.amazon.co.uk`.
fn is_amazon_shop(host: &str) -> bool {
    let name = host.strip_prefix("www.").unwrap_or(host);
    name.strip_prefix("amazon.")
        .is_some_and(|ending| AMAZON_SHOPS.contains(&ending))
}

/// The domain a streaming site is under, where its own sign-in pages are:
/// `spotify.com` for `open.spotify.com`.
fn domain_of(site: &str) -> &str {
    let mut dots = site.rmatch_indices('.');
    dots.next();
    match dots.next() {
        Some((dot, _)) => &site[dot + 1..],
        None => site,
    }
}

fn is_streaming(host: &str, path: &str) -> bool {
    STREAMING_SITES.iter().any(|site| is_under(host, site))
        || (is_amazon_shop(host) && path_is_in(path, AMAZON_VIDEO))
        // Dev tool: ORBIT_DEV_WEBKIT=<host> opens that host in WebKit too,
        // for a test page. A signed release reads no such setting.
        || crate::dev::var("ORBIT_DEV_WEBKIT").is_ok_and(|test| test == host)
}

/// Whether an address is somewhere a sign-in to a streaming site goes.
fn is_sign_in(host: &str, path: &str) -> bool {
    let own = || {
        STREAMING_SITES.iter().any(|site| {
            let domain = domain_of(site);
            SIGN_IN_NAMES
                .iter()
                .any(|name| is_under(host, &format!("{name}.{domain}")))
        })
    };
    let facebook = || {
        is_under(host, FACEBOOK)
            && (FACEBOOK_SIGN_IN
                .iter()
                .any(|prefix| path_is_in(path, prefix))
                || is_versioned_facebook_dialog(path))
    };
    SIGN_IN_SITES.iter().any(|site| is_under(host, site))
        || (is_amazon_shop(host) && path_is_in(path, AMAZON_SIGN_IN))
        || own()
        || facebook()
}

/// Facebook's sign-in dialog for other sites also comes with a version in
/// front: `/v19.0/dialog/oauth`.
fn is_versioned_facebook_dialog(path: &str) -> bool {
    let mut parts = path.trim_start_matches('/').split('/');
    let version = parts.next().unwrap_or("");
    version.starts_with('v')
        && version[1..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && version.len() > 1
        && parts.next() == Some("dialog")
}

/// The engine an address is shown in, or `None` for one that says nothing
/// about it: an empty one, `about:blank`, or a page of the browser's own.
pub(super) fn engine_for(url: &str) -> Option<Engine> {
    let (host, path) = parts_of(url)?;
    Some(if is_streaming(&host, path) {
        Engine::WebKit
    } else {
        Engine::Chromium
    })
}

/// The engine a page that is in `has` belongs in once it is at `url`. Like
/// [`engine_for`], except that a page in WebKit stays there for a sign-in.
fn engine_after(url: &str, has: Engine) -> Option<Engine> {
    let (host, path) = parts_of(url)?;
    let stays = has == Engine::WebKit && is_sign_in(&host, path);
    Some(if is_streaming(&host, path) || stays {
        Engine::WebKit
    } else {
        Engine::Chromium
    })
}

impl BrowserWindow {
    /// The engine a new page at `url` gets in this window.
    pub(super) fn engine_at(&self, url: &str) -> Engine {
        if self.is_private() {
            return Engine::Chromium;
        }
        engine_for(url).unwrap_or(Engine::Chromium)
    }

    /// Keeps a tab's page in the engine its address wants. Runs whenever the
    /// page says something has changed.
    pub(super) fn follow_engine(
        &mut self,
        tab_id: u64,
        webview: &Entity<Webview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_private() {
            return;
        }
        let (url, has) = {
            let page = webview.read(cx);
            (page.url(), page.engine())
        };
        if engine_after(&url, has).is_none_or(|wanted| wanted == has) {
            return;
        }
        // Not from in here: this is the old page speaking, and it is about
        // to go.
        cx.defer_in(window, move |this, window, cx| {
            this.change_engine(tab_id, window, cx)
        });
    }

    /// Gives a tab a page in the engine its address wants, in place of the
    /// one it has.
    fn change_engine(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((url, has, profile)) = self.tab_mut(tab_id).and_then(|tab| {
            let page = tab.webview.as_ref()?.read(cx);
            Some((page.url(), page.engine(), tab.profile.clone()))
        }) else {
            return;
        };
        // Asked for more than once, or the page has moved on since.
        if engine_after(&url, has).is_none_or(|wanted| wanted == has) {
            return;
        }
        let showing = self.active == Some(tab_id);
        let page = self.build_webview(tab_id, &url, profile.as_deref(), !showing, window, cx);
        let Some(tab) = self.tab_mut(tab_id) else {
            return;
        };
        // The old page goes with this: its view is taken out of the window.
        tab.webview = Some(page.clone());
        tab.crashed = None;
        if showing && self.command_bar.is_none() {
            window.focus(&gpui::Focusable::focus_handle(page.read(cx), cx), cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_sites_open_in_webkit_and_the_rest_in_chromium() {
        for url in [
            "https://www.netflix.com/browse",
            "https://netflix.com/",
            "HTTPS://WWW.NETFLIX.COM/watch/1?t=2",
            "https://www.disneyplus.com/home",
            "https://play.max.com/",
            "https://open.spotify.com/track/abc",
            "https://tv.apple.com/",
            "https://www.netflix.com:443/",
            "https://music.apple.com/se/album/1",
            "https://www.amazon.com/gp/video/detail/B0ABC",
            "https://amazon.co.uk/gp/video/storefront?ref=x",
            "https://www.amazon.de/gp/video",
        ] {
            assert_eq!(engine_for(url), Some(Engine::WebKit), "{url}");
        }
        for url in [
            "https://www.google.com/search?q=netflix.com",
            "https://example.com/netflix.com",
            // A name that only ends the same is another site.
            "https://notnetflix.com/",
            "https://netflix.com.example.org/",
            // Only its player is Spotify's protected one.
            "https://www.spotify.com/",
            "https://apple.com/",
            // Amazon is a shop, apart from its Prime Video.
            "https://www.amazon.com/",
            "https://www.amazon.com/dp/B0ABC",
            "https://www.amazon.com/gp/videogames",
            "https://www.amazon.com/s?k=/gp/video",
            "https://www.amazon.evil.com/gp/video",
            // A sign-in page opened by itself is a page like any other.
            "https://accounts.google.com/",
        ] {
            assert_eq!(engine_for(url), Some(Engine::Chromium), "{url}");
        }
    }

    #[test]
    fn an_address_that_is_no_site_asks_for_no_engine() {
        for url in ["", "about:blank", "orbit://settings", "file:///tmp/a.html"] {
            assert_eq!(engine_for(url), None, "{url}");
        }
        assert_eq!(
            parts_of("https://user@Example.com:8080/a?b=/c"),
            Some(("example.com".into(), "/a"))
        );
        assert_eq!(
            parts_of("https://example.com"),
            Some(("example.com".into(), ""))
        );
    }

    #[test]
    fn a_streaming_tab_stays_in_webkit_while_it_signs_in() {
        for url in [
            "https://accounts.spotify.com/en/login?continue=https%3A%2F%2Fopen.spotify.com",
            "https://challenge.spotify.com/c/abc",
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=1",
            "https://accounts.youtube.com/accounts/SetSID",
            "https://appleid.apple.com/auth/authorize",
            "https://idmsa.apple.com/appleauth/auth/signin",
            "https://www.facebook.com/login.php?skip_api_login=1",
            "https://www.facebook.com/login/device-based/regular/login/",
            "https://www.facebook.com/dialog/oauth?client_id=1",
            "https://www.facebook.com/v19.0/dialog/oauth?client_id=1",
            "https://m.facebook.com/checkpoint/",
            "https://auth.hulu.com/web/login",
            "https://login.disneyplus.com/",
            "https://www.amazon.com/ap/signin?openid.return_to=x",
            "https://www.amazon.co.uk/ap/mfa",
            // Still streaming, as it was.
            "https://www.netflix.com/login",
        ] {
            assert_eq!(
                engine_after(url, Engine::WebKit),
                Some(Engine::WebKit),
                "{url}"
            );
            // Where the page is in Chromium, signing in leaves it there.
            if engine_for(url) == Some(Engine::Chromium) {
                assert_eq!(
                    engine_after(url, Engine::Chromium),
                    Some(Engine::Chromium),
                    "{url}"
                );
            }
        }
    }

    #[test]
    fn a_streaming_tab_leaves_webkit_for_any_other_site() {
        for url in [
            "https://www.google.com/search?q=netflix",
            "https://mail.google.com/",
            "https://www.facebook.com/",
            "https://www.facebook.com/loginfo",
            "https://www.facebook.com/someone/posts/1",
            "https://www.facebook.com/vacation/dialog",
            "https://www.amazon.com/dp/B0ABC",
            "https://accounts.google.com.evil.example/",
            "https://login.example.com/",
            "https://www.apple.com/",
        ] {
            assert_eq!(
                engine_after(url, Engine::WebKit),
                Some(Engine::Chromium),
                "{url}"
            );
        }
        assert_eq!(engine_after("about:blank", Engine::WebKit), None);
    }

    #[test]
    fn a_streaming_site_is_under_its_own_domain() {
        assert_eq!(domain_of("open.spotify.com"), "spotify.com");
        assert_eq!(domain_of("netflix.com"), "netflix.com");
        assert_eq!(domain_of("tv.apple.com"), "apple.com");
    }
}
