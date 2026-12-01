//! Chromium's history, as the command bar uses it.
//!
//! Asking Chromium takes a trip through orbit-core's hidden page, far too slow
//! to wait for between keystrokes. So recent history is kept here, what each
//! query finds is added as it arrives, and ranking runs on this copy: typing
//! never waits for anything.
//!
//! Each profile has a history of its own in Chromium, so there is a copy for
//! each, asked of that profile's hidden page and named by the profile's key
//! (see `browser::profile_key`).

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use gpui::{App, AppContext as _, Context, Entity, Global};
use serde_json::Value;

/// How far back the copy reaches, and how many pages it may hold.
const RECENT_DAYS: u64 = 90;
const RECENT_LIMIT: u32 = 2000;
/// How many pages one typed query brings in.
const QUERY_LIMIT: u32 = 50;
/// How often the bar opening asks for all of that again.
const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// The most kept, however much queries add. Ranking this many took under 3 ms
/// a keystroke in a test build on a busy machine, well inside one frame.
const MAX_ENTRIES: usize = 4000;
const MAX_URL: usize = 2048;
const MAX_TITLE: usize = 300;
const DAY_MS: f64 = 86_400_000.;
/// How many days it takes a visit to count half as much.
const HALF_LIFE_DAYS: f64 = 14.;
/// Going to an address on purpose says more than following a link there.
const TYPED_WEIGHT: f64 = 4.;
/// The fewest visits that let a host take over Enter. One look at a site is
/// no reason to stop searching for its name.
const MIN_VISITS_TO_COMPLETE: u32 = 2;

// How much better one kind of match is than the next.
const HOST_PREFIX: f64 = 8.;
const LABEL_PREFIX: f64 = 5.;
const WORD_PREFIX: f64 = 3.;
const ANYWHERE: f64 = 1.;
/// A site's front page beats its deep pages, all else being equal.
const FRONT_PAGE: f64 = 1.5;

/// A page Chromium remembers. Everything in it came from a web page.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub url: String,
    pub title: String,
    pub visits: u32,
    pub typed: u32,
    /// Milliseconds since the epoch.
    pub last_visit: f64,
    /// The URL without its scheme or `www.`, lowercased.
    bare: String,
    /// `bare` as it was written, since paths and queries care about case.
    written: String,
    title_lower: String,
    /// Where the host ends in `bare`.
    host_end: usize,
}

impl Entry {
    pub fn new(url: &str, title: &str, visits: u32, typed: u32, last_visit: f64) -> Option<Self> {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        if url.len() > MAX_URL {
            return None;
        }
        let lower = rest.to_lowercase();
        let has_www = lower.starts_with("www.");
        let bare = if has_www { &lower[4..] } else { &lower }.to_string();
        let written = rest.get(if has_www { 4 } else { 0 }..).unwrap_or(rest);
        let host_end = bare.find(['/', '?', '#']).unwrap_or(bare.len());
        if host_end == 0 {
            return None;
        }
        let title: String = title.chars().take(MAX_TITLE).collect();
        Some(Self {
            url: url.to_string(),
            title_lower: title.to_lowercase(),
            title,
            visits,
            typed,
            last_visit,
            written: written.to_string(),
            bare,
            host_end,
        })
    }

    /// What follows the first `at` bytes of `bare`, in its own case. A rare
    /// character changes length when lowercased: then only `bare` lines up.
    fn written_from(&self, at: usize) -> Option<&str> {
        if self.written.len() == self.bare.len() {
            self.written.get(at..)
        } else {
            self.bare.get(at..)
        }
    }

    fn host(&self) -> &str {
        &self.bare[..self.host_end]
    }

    fn is_front_page(&self) -> bool {
        matches!(&self.bare[self.host_end..], "" | "/")
    }
}

/// How much a page is used: often, on purpose, and lately.
fn frecency(entry: &Entry, now: f64) -> f64 {
    let age_days = ((now - entry.last_visit) / DAY_MS).max(0.);
    let recency = 0.5_f64.powf(age_days / HALF_LIFE_DAYS);
    let use_count = 1. + f64::from(entry.visits) + TYPED_WEIGHT * f64::from(entry.typed);
    use_count.sqrt() * (0.1 + 0.9 * recency)
}

/// Whether `word` starts somewhere in `text` that a reader would call the
/// start of a word.
fn at_word_start(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        text[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric())
    })
}

/// How well one word of a query matches a page.
fn word_quality(entry: &Entry, word: &str) -> Option<f64> {
    let host = entry.host();
    if host.starts_with(word) {
        Some(HOST_PREFIX)
    } else if at_word_start(host, word) {
        Some(LABEL_PREFIX)
    } else if at_word_start(&entry.title_lower, word) {
        Some(WORD_PREFIX)
    } else if entry.bare.contains(word) || entry.title_lower.contains(word) {
        Some(ANYWHERE)
    } else {
        None
    }
}

/// The best pages for a query, best first. Every word has to match, and the
/// weakest match decides how good the page is.
pub fn rank<'a>(query: &str, entries: &'a [Entry], now: f64, limit: usize) -> Vec<&'a Entry> {
    let query = query.to_lowercase();
    let query = bare_query(&query);
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &Entry)> = entries
        .iter()
        .filter_map(|entry| {
            let quality = words
                .iter()
                .map(|word| word_quality(entry, word))
                .try_fold(f64::MAX, |lowest, quality| Some(lowest.min(quality?)))?;
            let front = if entry.is_front_page() {
                FRONT_PAGE
            } else {
                1.
            };
            Some((quality * front * frecency(entry, now), entry))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(limit);
    scored.into_iter().map(|(_, entry)| entry).collect()
}

/// What was typed, without what `bare` leaves out of an address.
fn bare_query(query: &str) -> &str {
    let query = query
        .strip_prefix("https://")
        .or_else(|| query.strip_prefix("http://"))
        .unwrap_or(query);
    query.strip_prefix("www.").unwrap_or(query)
}

/// What typing a query would finish as, shown after the cursor and gone to on
/// Enter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub url: String,
    /// The rest of the address, after what was typed.
    pub suffix: String,
}

/// Finishes what was typed as the host used most that starts with it. Once
/// there is a slash it finishes it as a whole address instead.
pub fn inline_completion(query: &str, entries: &[Entry], now: f64) -> Option<Completion> {
    let query = query.to_lowercase();
    if query.is_empty() || query.contains(char::is_whitespace) {
        return None;
    }
    if query.contains('/') {
        return complete_address(&query, entries, now);
    }
    let bare = bare_query(&query);
    if bare.is_empty() {
        return None;
    }
    let mut hosts: HashMap<&str, (f64, u32, u32, &Entry)> = HashMap::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.host().starts_with(bare))
    {
        let host = hosts.entry(entry.host()).or_insert((0., 0, 0, entry));
        host.0 += frecency(entry, now);
        host.1 += entry.visits;
        host.2 += entry.typed;
        if entry.last_visit > host.3.last_visit {
            host.3 = entry;
        }
    }
    let (host, (_, _, _, entry)) = hosts
        .into_iter()
        .filter(|(_, (_, visits, typed, _))| *visits >= MIN_VISITS_TO_COMPLETE || *typed > 0)
        .max_by(|a, b| a.1 .0.total_cmp(&b.1 .0).then(b.0.cmp(a.0)))?;
    Some(Completion {
        url: format!("{}/", origin(&entry.url)?),
        suffix: host.get(bare.len()..)?.to_string(),
    })
}

/// The scheme, host and port of a URL.
fn origin(url: &str) -> Option<&str> {
    let start = url.find("://")? + 3;
    let length = url[start..]
        .find(['/', '?', '#'])
        .unwrap_or(url.len() - start);
    url.get(..start + length)
}

fn complete_address(query: &str, entries: &[Entry], now: f64) -> Option<Completion> {
    let bare = bare_query(query);
    let best = entries
        .iter()
        .filter(|entry| entry.bare.starts_with(bare))
        .filter(|entry| entry.visits >= MIN_VISITS_TO_COMPLETE || entry.typed > 0)
        .max_by(|a, b| frecency(a, now).total_cmp(&frecency(b, now)))?;
    Some(Completion {
        url: best.url.clone(),
        suffix: best.written_from(bare.len())?.to_string(),
    })
}

/// Pages from orbit-core's hidden page. Only web pages count, and anything that
/// is not what it should be is dropped.
pub fn parse(value: &Value) -> Vec<Entry> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Entry::new(
                item["url"].as_str()?,
                item["title"].as_str().unwrap_or_default(),
                u32::try_from(item["visitCount"].as_u64().unwrap_or(0)).unwrap_or(u32::MAX),
                u32::try_from(item["typedCount"].as_u64().unwrap_or(0)).unwrap_or(u32::MAX),
                item["lastVisitTime"].as_f64().unwrap_or(0.),
            )
        })
        .collect()
}

/// Adds what was found to what is known. The newest word on a page wins, and
/// past the limit the longest unvisited go.
pub fn merge(known: &mut Vec<Entry>, found: Vec<Entry>) {
    let mut at: HashMap<String, usize> = known
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.url.clone(), index))
        .collect();
    for entry in found {
        match at.get(&entry.url) {
            Some(index) => known[*index] = entry,
            None => {
                at.insert(entry.url.clone(), known.len());
                known.push(entry);
            }
        }
    }
    if known.len() > MAX_ENTRIES {
        known.sort_by(|a, b| b.last_visit.total_cmp(&a.last_visit));
        known.truncate(MAX_ENTRIES);
    }
}

/// Milliseconds since the epoch, as history counts them.
pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0., |since| since.as_millis() as f64)
}

/// The app's copies of history, by profile key.
pub struct History {
    copies: HashMap<String, Copy>,
}

/// What is known of one profile's history.
#[derive(Default)]
struct Copy {
    entries: Vec<Entry>,
    refreshed: Option<Instant>,
}

struct HistoryHandle(Entity<History>);
impl Global for HistoryHandle {}

impl History {
    pub fn init(cx: &mut App) {
        let history = cx.new(|_| Self {
            copies: HashMap::new(),
        });
        cx.set_global(HistoryHandle(history));
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<HistoryHandle>().0.clone()
    }

    /// What is known of a profile's history.
    pub fn entries(&self, profile: &str) -> &[Entry] {
        self.copies
            .get(profile)
            .map_or(&[], |copy| copy.entries.as_slice())
    }

    pub fn add(&mut self, profile: &str, found: Vec<Entry>, cx: &mut Context<Self>) {
        let copy = self.copies.entry(profile.to_string()).or_default();
        merge(&mut copy.entries, found);
        cx.notify();
    }

    /// Adds pages from imported history. They only fill in what Chromium has
    /// not said: its own word on a page is newer.
    pub fn add_imported(&mut self, profile: &str, found: Vec<Entry>, cx: &mut Context<Self>) {
        let copy = self.copies.entry(profile.to_string()).or_default();
        let found: Vec<Entry> = found
            .into_iter()
            .filter(|entry| !copy.entries.iter().any(|known| known.url == entry.url))
            .collect();
        if !found.is_empty() {
            merge(&mut copy.entries, found);
            cx.notify();
        }
    }

    /// Brings a profile's copy up to date, unless it just was.
    pub fn refresh(&mut self, profile: &str, cx: &App) {
        let copy = self.copies.entry(profile.to_string()).or_default();
        if copy
            .refreshed
            .is_some_and(|last| last.elapsed() <= REFRESH_EVERY)
        {
            return;
        }
        // A profile whose page is not up yet is asked again next time.
        let since = now_ms() - RECENT_DAYS as f64 * DAY_MS;
        if request(profile, "", since, RECENT_LIMIT, cx) {
            copy.refreshed = Some(Instant::now());
            bring_imported(profile, "", RECENT_LIMIT, cx);
        }
    }

    /// Forgets a page in a profile: in the copy at once, and in Chromium.
    pub fn forget(&mut self, profile: &str, url: &str, cx: &mut Context<Self>) {
        if let Some(copy) = self.copies.get_mut(profile) {
            copy.entries.retain(|entry| entry.url != url);
        }
        let address = Value::from(url);
        crate::browser::eval_in_core_of(profile, &format!("window.__orbitForget?.({address})"), cx);
        let (profile, url) = (profile.to_string(), url.to_string());
        cx.background_spawn(
            async move { crate::browser_import::history::forget_url(&profile, &url) },
        )
        .detach();
        cx.notify();
    }

    /// Forgets everything, because something was deleted, and asks again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let profiles: Vec<String> = self.copies.keys().cloned().collect();
        self.copies.clear();
        for profile in profiles {
            self.refresh(&profile, cx);
        }
        cx.notify();
    }
}

/// Asks a profile's hidden page, and says whether there was one to ask.
fn request(profile: &str, text: &str, since: f64, limit: u32, cx: &App) -> bool {
    let text = Value::from(text);
    crate::browser::eval_in_core_of(
        profile,
        &format!("window.__orbitHistory?.({text}, {since}, {limit})"),
        cx,
    )
}

/// Looks further back for a query, however long ago it was visited.
pub fn request_query(profile: &str, query: &str, cx: &App) {
    request(profile, query, 0., QUERY_LIMIT, cx);
    bring_imported(profile, query, QUERY_LIMIT, cx);
}

/// Looks in history imported from other browsers, off the main thread, and
/// adds what it finds. An empty query brings the most recent pages.
fn bring_imported(profile: &str, query: &str, limit: u32, cx: &App) {
    let (profile, query) = (profile.to_string(), query.to_string());
    cx.spawn(async move |cx| {
        let found =
            cx.background_executor()
                .spawn({
                    let profile = profile.clone();
                    async move {
                        crate::browser_import::history::search(&profile, &query, limit as usize)
                    }
                })
                .await;
        let entries: Vec<Entry> = found
            .iter()
            .filter_map(|page| {
                Entry::new(
                    &page.url,
                    &page.title,
                    page.visits,
                    page.typed,
                    page.last_visit as f64,
                )
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        cx.update(|cx| {
            History::global(cx).update(cx, |history, cx| {
                history.add_imported(&profile, entries, cx)
            })
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: f64 = 1_800_000_000_000.;

    fn entry(url: &str, title: &str, visits: u32, typed: u32, days_ago: f64) -> Entry {
        Entry::new(url, title, visits, typed, NOW - days_ago * DAY_MS).unwrap()
    }

    fn urls<'a>(query: &str, entries: &'a [Entry]) -> Vec<&'a str> {
        rank(query, entries, NOW, 10)
            .into_iter()
            .map(|entry| entry.url.as_str())
            .collect()
    }

    #[test]
    fn a_site_used_daily_beats_one_used_long_ago() {
        let entries = [
            entry("https://old.example/", "Rust", 50, 5, 200.),
            entry("https://new.example/", "Rust", 10, 2, 0.5),
        ];
        assert_eq!(urls("rust", &entries)[0], "https://new.example/");
    }

    #[test]
    fn typing_an_address_counts_for_more_than_following_a_link() {
        let entries = [
            entry("https://linked.example/", "Rust", 6, 0, 1.),
            entry("https://typed.example/", "Rust", 3, 3, 1.),
        ];
        assert_eq!(urls("rust", &entries)[0], "https://typed.example/");
    }

    #[test]
    fn the_host_matters_more_than_the_title() {
        let entries = [
            entry(
                "https://news.example/git-guide",
                "Git for beginners",
                9,
                0,
                1.,
            ),
            entry("https://github.com/", "GitHub", 9, 0, 1.),
        ];
        assert_eq!(urls("git", &entries)[0], "https://github.com/");
    }

    #[test]
    fn every_word_has_to_match() {
        let entries = [
            entry("https://a.example/rust", "Rust book", 1, 0, 1.),
            entry("https://b.example/go", "Go book", 1, 0, 1.),
        ];
        assert_eq!(urls("book rust", &entries), ["https://a.example/rust"]);
        assert!(urls("python", &entries).is_empty());
    }

    #[test]
    fn a_word_inside_a_longer_word_is_a_poor_match() {
        let entries = [
            entry("https://a.example/", "Trusty tools", 9, 0, 1.),
            entry("https://b.example/", "The rust book", 9, 0, 1.),
        ];
        assert_eq!(urls("rust", &entries)[0], "https://b.example/");
    }

    #[test]
    fn typing_git_finishes_as_the_host_used_most() {
        let entries = [
            entry("https://gitlab.com/x", "GitLab", 3, 0, 20.),
            entry("https://www.github.com/rust-lang/rust", "Rust", 30, 2, 1.),
            entry("https://www.github.com/zed/gpui", "gpui", 30, 0, 1.),
        ];
        let completion = inline_completion("git", &entries, NOW).unwrap();
        assert_eq!(completion.url, "https://www.github.com/");
        assert_eq!(completion.suffix, "hub.com");
    }

    #[test]
    fn a_host_seen_once_does_not_take_over_enter() {
        let entries = [entry("https://rust-lang.org/", "Rust", 1, 0, 1.)];
        assert_eq!(inline_completion("rust", &entries, NOW), None);
        let entries = [entry("https://rust-lang.org/", "Rust", 1, 1, 1.)];
        assert!(inline_completion("rust", &entries, NOW).is_some());
    }

    #[test]
    fn a_query_with_spaces_is_not_completed() {
        let entries = [entry("https://github.com/", "GitHub", 9, 9, 1.)];
        assert_eq!(inline_completion("git hub", &entries, NOW), None);
        assert_eq!(inline_completion("", &entries, NOW), None);
    }

    #[test]
    fn a_whole_host_has_nothing_left_to_finish() {
        let entries = [entry("https://github.com/", "GitHub", 9, 9, 1.)];
        let completion = inline_completion("github.com", &entries, NOW).unwrap();
        assert_eq!(completion.suffix, "");
    }

    #[test]
    fn a_slash_finishes_the_address_rather_than_the_host() {
        let entries = [
            entry("https://github.com/rust-lang/rust", "Rust", 9, 1, 1.),
            entry("https://github.com/zed/gpui", "gpui", 9, 1, 1.),
        ];
        let completion = inline_completion("github.com/ru", &entries, NOW).unwrap();
        assert_eq!(completion.url, "https://github.com/rust-lang/rust");
        assert_eq!(completion.suffix, "st-lang/rust");
    }

    #[test]
    fn a_host_with_a_port_keeps_it() {
        let entries = [entry("http://localhost:3000/app", "App", 5, 1, 1.)];
        let completion = inline_completion("loc", &entries, NOW).unwrap();
        assert_eq!(completion.url, "http://localhost:3000/");
        assert_eq!(completion.suffix, "alhost:3000");
    }

    #[test]
    fn only_web_pages_come_in_and_bad_fields_are_dropped() {
        let parsed = parse(&json!([
            { "url": "https://a.example/", "title": "A", "visitCount": 3,
              "typedCount": 1, "lastVisitTime": 5.0 },
            { "url": "chrome-extension://x/y.html", "title": "No" },
            { "url": "javascript:alert(1)", "title": "No" },
            { "url": "https://", "title": "No" },
            { "title": "No url" },
            { "url": 7 },
        ]));
        assert_eq!(parsed.len(), 1);
        assert_eq!((parsed[0].visits, parsed[0].typed), (3, 1));
        assert!(parse(&json!({ "url": "https://a.example/" })).is_empty());
    }

    #[test]
    fn a_huge_title_or_address_is_cut_down_or_refused() {
        let title = "x".repeat(MAX_TITLE * 2);
        let parsed = Entry::new("https://a.example/", &title, 1, 0, 0.).unwrap();
        assert_eq!(parsed.title.len(), MAX_TITLE);
        let url = format!("https://a.example/{}", "y".repeat(MAX_URL));
        assert!(Entry::new(&url, "", 1, 0, 0.).is_none());
    }

    #[test]
    fn merging_keeps_one_of_each_page_and_the_newest_word_on_it() {
        let mut known = vec![entry("https://a.example/", "Old", 1, 0, 2.)];
        merge(
            &mut known,
            vec![
                entry("https://a.example/", "New", 2, 0, 1.),
                entry("https://b.example/", "B", 1, 0, 1.),
            ],
        );
        assert_eq!(known.len(), 2);
        assert_eq!(known[0].title, "New");
    }

    #[test]
    fn past_the_limit_the_longest_unvisited_go() {
        let mut known = Vec::new();
        let found = (0..MAX_ENTRIES + 10)
            .map(|day| entry(&format!("https://{day}.example/"), "", 1, 0, day as f64))
            .collect();
        merge(&mut known, found);
        assert_eq!(known.len(), MAX_ENTRIES);
        assert_eq!(known[0].url, "https://0.example/");
        assert!(known.iter().all(|e| e.url != "https://4009.example/"));
    }

    #[test]
    fn a_completed_path_keeps_its_case() {
        let entries = [Entry::new("https://www.a.example/Docs/Page", "", 5, 1, 0.).unwrap()];
        let found = inline_completion("A.example/d", &entries, 0.).unwrap();
        assert_eq!(found.suffix, "ocs/Page");
    }
}
