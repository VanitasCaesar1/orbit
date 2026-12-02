//! A WebKit page's icon, for its tab.
//!
//! Chromium names a page's icons and fetches them for us
//! (`on_favicon_urlchange`). WebKit does neither for an application's own
//! views, so a script of ours in the page names them instead. It runs in a
//! world of its own, which the page can neither see nor post to: it lists
//! the page's icons, best first for a tab, and again whenever the page
//! changes them. The icon is then fetched here, off the main thread, and
//! handed in on the pump's next pass.
//!
//! What the script says is still taken as untrusted: only web addresses, so
//! many and so long, and one download at a time per page, the newest list
//! winning. A page on the open web cannot have its icon fetched from this
//! Mac or the network it is on (see [`Reach`]), and an icon that says it is
//! huge is turned away before it is drawn out.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io::{self, Read},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui::RenderImage;

use super::shared::Shared;

/// The name the script posts to, in its own world.
pub(super) const HANDLER: &std::ffi::CStr = c"orbitIcon";

/// Lists the page's icons, best first for a tab: sized nearest 32 px and not
/// below, then the rest, SVG last (it is not drawn here), and the site's
/// `/favicon.ico` after all of them. Posts again when the page changes them.
pub(super) const SCRIPT: &std::ffi::CStr = cr#"(() => {
  let last = '';
  const post = (() => {
    // The list said last, so an unchanged one is not said again.
    return () => {
      const rels = /(^|\s)(icon|apple-touch-icon(-precomposed)?)(\s|$)/i;
      const score = link => {
        const rel = link.rel.toLowerCase();
        const type = (link.type || '').toLowerCase();
        if (type.includes('svg') || /\.svg([?#]|$)/i.test(link.href)) return 1e6;
        const size = /(\d+)x(\d+)/i.exec(link.getAttribute('sizes') || '');
        if (size) {
          const side = +size[1];
          return side >= 32 ? side - 32 : (32 - side) * 2;
        }
        return rel.includes('apple-touch') ? 148 : 8;
      };
      const urls = [...document.querySelectorAll('link[rel][href]')]
        .filter(link => rels.test(link.rel))
        .map(link => [score(link), link.href])
        .sort((a, b) => a[0] - b[0])
        .map(([, href]) => href)
        .filter(href => /^https?:/i.test(href));
      if (/^https?:$/.test(location.protocol)) urls.push(location.origin + '/favicon.ico');
      const unique = [...new Set(urls)].slice(0, 6);
      const said = JSON.stringify(unique);
      if (said === last) return;
      last = said;
      window.webkit.messageHandlers.orbitIcon.postMessage(unique);
    };
  })();
  post();
  new MutationObserver(post).observe(document.head || document.documentElement, {
    childList: true, subtree: true, attributes: true,
    attributeFilter: ['href', 'rel', 'sizes', 'type'],
  });
  // A page back from the back/forward cache keeps this script's memory, but
  // its tab may have lost the icon meanwhile: say the list again.
  addEventListener('pageshow', event => {
    if (event.persisted) last = '';
    post();
  });
})();"#;

/// How many addresses of a list are looked at, and how long each may be.
const MAX_CANDIDATES: usize = 6;
const MAX_URL: usize = 2048;
/// The most an icon may weigh, and how long fetching it may take.
const MAX_BYTES: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// How many redirects an icon's address may go through.
const MAX_REDIRECTS: usize = 5;
/// The largest icon that is drawn out at all, a side, and the most decoding
/// it may take: a small file can say it is enormous.
const MAX_DECODED_SIDE: u32 = 1024;
const MAX_DECODE_ALLOC: u64 = 16 * 1024 * 1024;
/// The side an icon is drawn at for a 16 pt tab on a Retina display.
const SIDE: u32 = 32;
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
                          (KHTML, like Gecko) Version/18.6 Safari/605.1.15";

/// What is known of one page's icon, on the main thread.
#[derive(Default)]
struct Icon {
    /// The page's latest list.
    candidates: Vec<String>,
    /// A download is under way.
    busy: bool,
    /// The site the list is for.
    site: String,
}

/// A finished download: the page it is for ([`Shared::page_id`]), the
/// ticket it went out with, which of the list it was, and the icon in BGRA
/// with its size, if one came.
type Finished = (u64, u64, usize, Option<(Vec<u8>, u32, u32)>);

/// What the download threads hand back, and which pages are still there to
/// take it. Under one lock, so a download that ends just as its page goes
/// away is dropped and not kept for nobody.
#[derive(Default)]
struct Inbox {
    live: HashSet<u64>,
    finished: Vec<Finished>,
}

impl Inbox {
    /// Keeps `done` if its page is still there.
    fn deliver(&mut self, done: Finished) -> bool {
        let live = self.live.contains(&done.0);
        if live {
            self.finished.push(done);
        }
        live
    }

    /// Takes what came for `key`.
    fn take(&mut self, key: u64) -> Vec<Finished> {
        if !self.finished.iter().any(|done| done.0 == key) {
            return Vec::new();
        }
        let (mine, others) = self.finished.drain(..).partition(|done| done.0 == key);
        self.finished = others;
        mine
    }

    fn forget(&mut self, key: u64) {
        self.live.remove(&key);
        self.finished.retain(|done| done.0 != key);
    }
}

thread_local! {
    static ICONS: RefCell<HashMap<u64, Icon>> = RefCell::default();
}
static INBOX: Mutex<Option<Inbox>> = Mutex::new(None);
/// One decode at a time, whatever the number of pages.
static DECODING: Mutex<()> = Mutex::new(());

fn inbox<T>(f: impl FnOnce(&mut Inbox) -> T) -> Option<T> {
    let mut inbox = INBOX.lock().ok()?;
    Some(f(inbox.get_or_insert_with(Inbox::default)))
}

fn key_of(page: &Shared) -> u64 {
    page.page_id()
}

/// The host of an address: what tells one site from another here.
fn site_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..end];
    host.rsplit_once('@').map_or(host, |(_, host)| host)
}

/// Keeps what a list from the page may hold: web addresses, so many, so long.
pub(super) fn sanitize(candidates: Vec<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for url in candidates {
        if kept.len() == MAX_CANDIDATES {
            break;
        }
        let lower = url.get(..8).unwrap_or(&url).to_ascii_lowercase();
        let web = lower.starts_with("https://") || lower.starts_with("http://");
        if web && url.len() <= MAX_URL && !site_of(&url).is_empty() && !kept.contains(&url) {
            kept.push(url);
        }
    }
    kept
}

/// The page's script sent its list.
pub(super) fn listed(page: &Shared, candidates: Vec<String>) {
    // The address may have moved since the pump last looked: take it in
    // first, so a new site's list is not wiped by the move noticed after.
    page.follow_webkit();
    let candidates = sanitize(candidates);
    let key = key_of(page);
    inbox(|inbox| inbox.live.insert(key));
    let start = ICONS.with_borrow_mut(|icons| {
        let icon = icons.entry(key).or_default();
        if icon.candidates == candidates {
            return None;
        }
        icon.candidates = candidates;
        let ticket = page.next_favicon_request();
        if icon.candidates.is_empty() {
            page.set_favicon(ticket, None);
            return None;
        }
        // One at a time: what is under way finishes, sees it is out of
        // date, and starts on this list then.
        (!icon.busy).then(|| {
            icon.busy = true;
            (ticket, icon.candidates[0].clone(), icon.site.clone())
        })
    });
    if let Some((ticket, url, site)) = start {
        fetch(key, ticket, 0, url, site);
    }
}

/// On every pass of the pump, after the page's address is taken in: a new
/// site loses the old one's icon, and finished downloads are handed in.
pub(super) fn follow(page: &Shared, url: &str) {
    let key = key_of(page);
    let site = site_of(url);
    let moved = ICONS.with_borrow_mut(|icons| {
        let icon = icons.entry(key).or_default();
        if icon.site == site || site.is_empty() {
            return false;
        }
        let had = !icon.site.is_empty();
        icon.site = site.to_string();
        icon.candidates.clear();
        had
    });
    if moved {
        let ticket = page.next_favicon_request();
        page.set_favicon(ticket, None);
    }

    let finished = inbox(|inbox| inbox.take(key)).unwrap_or_default();
    for (_, ticket, index, icon) in finished {
        let next = ICONS.with_borrow_mut(|icons| {
            let state = icons.get_mut(&key)?;
            state.busy = false;
            let current = page.current_favicon_request();
            if ticket != current {
                // A newer list came meanwhile: start on it.
                let url = state.candidates.first()?.clone();
                state.busy = true;
                return Some((current, 0, url, state.site.clone()));
            }
            if let Some((pixels, width, height)) = icon {
                page.set_favicon(ticket, render_image(pixels, width, height));
                return None;
            }
            // That one would not do: the next on the list, or none at all.
            match state.candidates.get(index + 1) {
                Some(url) => {
                    state.busy = true;
                    Some((ticket, index + 1, url.clone(), state.site.clone()))
                }
                None => {
                    page.set_favicon(ticket, None);
                    None
                }
            }
        });
        if let Some((ticket, index, url, site)) = next {
            fetch(key, ticket, index, url, site);
        }
    }
}

/// The page is gone.
pub(super) fn forget(page: &Shared) {
    let key = key_of(page);
    ICONS.with_borrow_mut(|icons| icons.remove(&key));
    inbox(|inbox| inbox.forget(key));
}

/// Fetches and decodes `url` on a thread of its own, and wakes the pump to
/// hand it in. `site` is the page's own host, which says what the fetch may
/// reach.
fn fetch(key: u64, ticket: u64, index: usize, url: String, site: String) {
    let spawned = std::thread::Builder::new()
        .name("webkit-icon".into())
        .spawn(move || {
            let reach = Reach::of_page(&site);
            let icon = download(&url, reach).and_then(|bytes| decode(&bytes));
            log::debug!("webkit favicon {url}: {}", icon.is_some());
            inbox(|inbox| inbox.deliver((key, ticket, index, icon)));
            super::pump::schedule(0.);
        });
    if spawned.is_err() {
        inbox(|inbox| inbox.deliver((key, ticket, index, None)));
    }
}

/// Which addresses an icon may be fetched from. A page on the open web gets
/// its icons from the open web only: not from this Mac, the network it is
/// on, or names only that network knows. A page served from there may have
/// its icon from there too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    Public,
    Local,
}

impl Reach {
    /// What a page on `site` (its host, with any port) may reach.
    fn of_page(site: &str) -> Self {
        let host = host_of(site);
        // A page with no host of its own (a blank one, say) gets nothing
        // beyond the open web.
        if host.is_empty() {
            return Self::Public;
        }
        if is_local_name(host) {
            return Self::Local;
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            return if is_public(ip) {
                Self::Public
            } else {
                Self::Local
            };
        }
        // A name of the page's own network, an intranet's say.
        let local = (host, 443)
            .to_socket_addrs()
            .map(|mut addrs| addrs.any(|addr| !is_public(addr.ip())))
            .unwrap_or(false);
        if local {
            Self::Local
        } else {
            Self::Public
        }
    }
}

/// The host of `host:port`, a bracketed IPv6 address's brackets taken off.
fn host_of(netloc: &str) -> &str {
    if let Some(rest) = netloc.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    match netloc.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => host,
        _ => netloc,
    }
}

/// Names that only ever mean this Mac or the network it is on.
fn is_local_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
        || !host.contains('.') && host.parse::<IpAddr>().is_err()
}

/// Whether an address is out on the internet: not this Mac, a private or
/// shared network, a link-local one, or anything reserved.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                // Shared address space, carrier-grade NAT.
                || a == 100 && (64..128).contains(&b)
                // Benchmarking, and the reserved block above 240.
                || a == 198 && (b == 18 || b == 19)
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local, fc00::/7.
                || first & 0xfe00 == 0xfc00
                // Link-local, fe80::/10.
                || first & 0xffc0 == 0xfe80
                // Site-local, deprecated, fec0::/10.
                || first & 0xffc0 == 0xfec0
                // Documentation, 2001:db8::/32.
                || first == 0x2001 && v6.segments()[1] == 0x0db8
                // NAT64 and the IPv4-compatible block carry IPv4 inside.
                || first == 0x0064 && v6.segments()[1] == 0xff9b
                || v6.segments()[..6].iter().all(|segment| *segment == 0))
        }
    }
}

/// Resolves names for the icon fetcher, keeping only the addresses the page
/// may reach. The connection goes to the addresses given here, so a name
/// that answers differently the second time is still held to them.
struct Resolver(Reach);

impl ureq::Resolver for Resolver {
    fn resolve(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
        let refused = || io::Error::new(io::ErrorKind::PermissionDenied, "not for an icon");
        if self.0 == Reach::Public && is_local_name(host_of(netloc)) {
            return Err(refused());
        }
        let addrs: Vec<SocketAddr> = netloc
            .to_socket_addrs()?
            .filter(|addr| self.0 == Reach::Local || is_public(addr.ip()))
            .collect();
        if addrs.is_empty() {
            return Err(refused());
        }
        Ok(addrs)
    }
}

fn download(url: &str, reach: Reach) -> Option<Vec<u8>> {
    let agent = ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        // Followed here, to look at each step.
        .redirects(0)
        .resolver(Resolver(reach))
        .user_agent(USER_AGENT)
        .build();
    let mut url = url::Url::parse(url).ok()?;
    for _ in 0..=MAX_REDIRECTS {
        let response = agent.get(url.as_str()).call().ok()?;
        if (300..400).contains(&response.status()) {
            let next = url.join(response.header("location")?).ok()?;
            if !redirect_allowed(&url, &next) {
                return None;
            }
            url = next;
            continue;
        }
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        return (bytes.len() as u64 <= MAX_BYTES).then_some(bytes);
    }
    None
}

/// A redirect stays on the web, and a secure address does not hand over to
/// an insecure one.
fn redirect_allowed(from: &url::Url, to: &url::Url) -> bool {
    matches!(
        (from.scheme(), to.scheme()),
        (_, "https") | ("http", "http")
    )
}

/// The icon at most [`SIDE`] px a side, in BGRA with straight alpha, as
/// gpui's images are. One that says it is larger than
/// [`MAX_DECODED_SIDE`] a side is not drawn out at all.
pub(super) fn decode(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let _one_at_a_time = DECODING.lock().ok()?;
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_SIDE);
    limits.max_image_height = Some(MAX_DECODED_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let image = if image.width() > SIDE || image.height() > SIDE {
        image.resize(SIDE, SIDE, image::imageops::FilterType::Lanczos3)
    } else {
        image
    };
    let mut pixels = image.to_rgba8();
    let (width, height) = pixels.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some((pixels.into_raw(), width, height))
}

fn render_image(pixels: Vec<u8>, width: u32, height: u32) -> Option<Arc<RenderImage>> {
    let buffer = image::ImageBuffer::from_raw(width, height, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_is_its_host() {
        assert_eq!(
            site_of("https://www.netflix.com/browse?x=1"),
            "www.netflix.com"
        );
        assert_eq!(
            site_of("https://user@host.example:8080#a"),
            "host.example:8080"
        );
        assert_eq!(site_of("about:blank"), "");
    }

    #[test]
    fn only_web_addresses_so_many_and_so_long() {
        let long = format!("https://a.example/{}", "x".repeat(MAX_URL));
        let kept = sanitize(vec![
            "javascript:alert(1)".into(),
            "data:image/png;base64,AAAA".into(),
            "file:///etc/passwd".into(),
            long,
            "https://a.example/i.png".into(),
            "https://a.example/i.png".into(),
            "HTTP://b.example/favicon.ico".into(),
            "https://".into(),
        ]);
        assert_eq!(
            kept,
            vec![
                "https://a.example/i.png".to_string(),
                "HTTP://b.example/favicon.ico".to_string()
            ]
        );
        let many = (0..20)
            .map(|n| format!("https://a.example/{n}.png"))
            .collect();
        assert_eq!(sanitize(many).len(), MAX_CANDIDATES);
    }

    #[test]
    fn the_open_web_cannot_reach_this_mac_or_its_network() {
        for local in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public(local.parse().unwrap()), "{local}");
        }
        for public in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        for name in [
            "localhost",
            "a.localhost",
            "printer.local",
            "router",
            "x.home.arpa",
        ] {
            assert!(is_local_name(name), "{name}");
        }
        assert!(!is_local_name("www.netflix.com"));

        let public = Resolver(Reach::Public);
        assert!(ureq::Resolver::resolve(&public, "127.0.0.1:80").is_err());
        assert!(ureq::Resolver::resolve(&public, "[::1]:80").is_err());
        assert!(ureq::Resolver::resolve(&public, "localhost:8080").is_err());
        assert!(ureq::Resolver::resolve(&public, "1.1.1.1:443").is_ok());
        let local = Resolver(Reach::Local);
        assert!(ureq::Resolver::resolve(&local, "127.0.0.1:80").is_ok());

        assert_eq!(Reach::of_page("www.netflix.com"), Reach::Public);
        assert_eq!(Reach::of_page("localhost:8771"), Reach::Local);
        assert_eq!(Reach::of_page("192.168.1.10"), Reach::Local);
        assert_eq!(Reach::of_page("[::1]:8080"), Reach::Local);
        assert_eq!(Reach::of_page(""), Reach::Public);
        assert_eq!(host_of("[::1]:8080"), "::1");
        assert_eq!(host_of("a.example:443"), "a.example");
    }

    #[test]
    fn a_secure_address_does_not_redirect_to_an_insecure_one() {
        let url = |text| url::Url::parse(text).unwrap();
        assert!(redirect_allowed(
            &url("https://a.example/"),
            &url("https://b.example/")
        ));
        assert!(redirect_allowed(
            &url("http://a.example/"),
            &url("https://a.example/")
        ));
        assert!(redirect_allowed(
            &url("http://a.example/"),
            &url("http://b.example/")
        ));
        assert!(!redirect_allowed(
            &url("https://a.example/"),
            &url("http://a.example/")
        ));
        assert!(!redirect_allowed(
            &url("https://a.example/"),
            &url("file:///etc/passwd")
        ));
    }

    #[test]
    fn what_comes_for_a_page_that_went_away_is_dropped() {
        let mut inbox = Inbox::default();
        inbox.live.insert(1);
        assert!(inbox.deliver((1, 1, 0, None)));
        inbox.forget(1);
        assert!(inbox.finished.is_empty());
        // A download that ends after its page went is never kept.
        assert!(!inbox.deliver((1, 2, 0, None)));
        assert!(inbox.finished.is_empty());
        inbox.live.insert(2);
        inbox.deliver((2, 1, 0, None));
        assert!(inbox.take(1).is_empty());
        assert_eq!(inbox.take(2).len(), 1);
        assert!(inbox.finished.is_empty());
    }

    #[test]
    fn an_icon_that_says_it_is_huge_is_not_drawn_out() {
        // A PNG that is small on the wire but 2000 px a side.
        let mut png = Vec::new();
        let big = image::GrayImage::new(2000, 2000);
        image::DynamicImage::ImageLuma8(big)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert!(png.len() < MAX_BYTES as usize);
        assert!(decode(&png).is_none());
    }

    #[test]
    fn a_big_icon_comes_down_to_a_tabs_size_in_bgra() {
        let mut png = Vec::new();
        let red = image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(red)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (pixels, width, height) = decode(&png).unwrap();
        assert_eq!((width, height), (32, 32));
        assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
        assert!(decode(b"not an image").is_none());
    }
}
