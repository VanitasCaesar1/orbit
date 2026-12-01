//! History from other browsers, kept where the command bar can search it.
//!
//! Each Chromium profile has a `History` database. The alternative to
//! reading it here was `chrome.history.addUrl` through orbit-core, which would
//! have lost nearly everything that makes history useful: that call takes only
//! an address, stamps the visit with the time of the call, and only reaches
//! the one profile the extension is sure to be in. Writing into Chromium's own
//! database was out too, as it is locked while the browser runs and its layout
//! changes between versions. So visits go into a small database of Orbit's,
//! with their times, and each profile's visits go in one transaction: a
//! failure leaves what was there. The other browser may be running and hold
//! its database locked, so it is copied first and the copy read.
//!
//! Firefox and Zen keep history in `places.sqlite`, laid out otherwise; how
//! that is read is in [`super::firefox`], and it lands in the same tables.
//!
//! This uses the SQLite that comes with macOS, not a bundled copy, so there is
//! no C to compile and nothing extra to ship.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{params, Connection, OpenFlags};

/// Chromium counts microseconds from 1601, this many milliseconds before the
/// Unix epoch.
const CHROMIUM_EPOCH_MS: i64 = 11_644_473_600_000;

/// A browser profile's history, and the Orbit profile it goes to.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The Orbit profile's key (see `browser::profile_key`).
    pub profile: String,
    /// The other browser's profile folder.
    pub dir: PathBuf,
    /// What to call it if it cannot be read: "Google Chrome (Work)".
    pub label: String,
    /// A Firefox or Zen profile, whose history is in `places.sqlite`.
    pub firefox: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub visits: usize,
    /// The profiles that could not be read, and why.
    pub failed: Vec<String>,
}

fn store_path() -> Option<PathBuf> {
    Some(crate::prefs::profile_dir()?.join("Imported History.sqlite"))
}

fn open_store(path: &Path) -> rusqlite::Result<Connection> {
    let store = Connection::open(path)?;
    store.execute_batch(
        "CREATE TABLE IF NOT EXISTS pages (
            id INTEGER PRIMARY KEY,
            profile TEXT NOT NULL,
            url TEXT NOT NULL,
            title TEXT NOT NULL,
            visit_count INTEGER NOT NULL,
            typed_count INTEGER NOT NULL,
            last_visit INTEGER NOT NULL,
            UNIQUE (profile, url)
        );
        CREATE TABLE IF NOT EXISTS visits (
            page INTEGER NOT NULL REFERENCES pages (id),
            visited_at INTEGER NOT NULL,
            transition INTEGER NOT NULL,
            PRIMARY KEY (page, visited_at)
        ) WITHOUT ROWID;",
    )?;
    Ok(store)
}

/// A copy of a browser's database, gone when dropped. The browser may hold
/// the real one locked, and it only ever needs reading.
pub(super) struct DatabaseCopy {
    dir: PathBuf,
    name: std::ffi::OsString,
}

static NEXT_COPY: AtomicU64 = AtomicU64::new(0);

impl DatabaseCopy {
    /// Copies `database`, and what the browser has not yet folded into it,
    /// into a folder of its own inside `folder`.
    pub(super) fn of(database: &Path, folder: &Path) -> std::io::Result<Self> {
        let name = database
            .file_name()
            .ok_or(std::io::ErrorKind::InvalidInput)?
            .to_os_string();
        let number = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
        let dir = folder.join(format!(".import-history-{}-{number}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let copy = Self { dir, name };
        fs::copy(database, copy.path())?;
        for extra in ["-journal", "-wal"] {
            let mut extra_name = copy.name.clone();
            extra_name.push(extra);
            let file = database.with_file_name(&extra_name);
            if file.is_file() {
                fs::copy(file, copy.dir.join(extra_name))?;
            }
        }
        Ok(copy)
    }

    pub(super) fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
}

impl Drop for DatabaseCopy {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).ok();
    }
}

/// Copies a Chromium `History`'s pages and visits, attached as `other`, and
/// says how many visits were new. Pages Chromium hid (redirects, frames) and
/// anything that is not the web stay out.
fn copy_chromium(transaction: &Connection, profile: &str) -> rusqlite::Result<usize> {
    transaction.execute(
        "INSERT INTO pages (profile, url, title, visit_count, typed_count, last_visit)
         SELECT ?1, url, title, visit_count, typed_count, last_visit_time / 1000 - ?2
         FROM other.urls
         WHERE hidden = 0 AND (url LIKE 'https://%' OR url LIKE 'http://%')
         ON CONFLICT (profile, url) DO UPDATE SET
            title = excluded.title,
            visit_count = max(visit_count, excluded.visit_count),
            typed_count = max(typed_count, excluded.typed_count),
            last_visit = max(last_visit, excluded.last_visit)",
        params![profile, CHROMIUM_EPOCH_MS],
    )?;
    // Transition types 3 and 4 are subframes, which nobody chose to visit.
    transaction.execute(
        "INSERT OR IGNORE INTO visits (page, visited_at, transition)
         SELECT pages.id, other.visits.visit_time / 1000 - ?2, other.visits.transition
         FROM other.visits
         JOIN other.urls ON other.urls.id = other.visits.url
         JOIN pages ON pages.profile = ?1 AND pages.url = other.urls.url
         WHERE other.visits.transition & 255 NOT IN (3, 4)",
        params![profile, CHROMIUM_EPOCH_MS],
    )
}

/// Brings one profile's history in, all of it or none of it. Visits Orbit
/// has already are skipped, so importing again adds only what is new.
fn import_one(source: &Source, store: &Connection, store_path: &Path) -> Result<usize, String> {
    let database = if source.firefox {
        super::firefox::places(&source.dir)?
    } else {
        source.dir.join("History")
    };
    let folder = store_path.parent().unwrap_or(Path::new("."));
    let copy = DatabaseCopy::of(&database, folder).map_err(|error| error.to_string())?;
    let profile = source.profile.as_str();
    store
        .execute(
            "ATTACH DATABASE ?1 AS other",
            [copy.path().to_string_lossy().as_ref()],
        )
        .map_err(|error| error.to_string())?;
    let imported = (|| -> rusqlite::Result<usize> {
        let transaction = store.unchecked_transaction()?;
        let visits = if source.firefox {
            super::firefox::copy_history(&transaction, profile)?
        } else {
            copy_chromium(&transaction, profile)?
        };
        transaction.commit()?;
        Ok(visits)
    })();
    store.execute("DETACH DATABASE other", []).ok();
    imported.map_err(|error| error.to_string())
}

pub(super) fn import_into(sources: &[Source], path: &Path) -> Outcome {
    let mut outcome = Outcome::default();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).ok();
    }
    let store = match open_store(path) {
        Ok(store) => store,
        Err(error) => {
            log::warn!("could not open the history store: {error}");
            outcome.failed.push("any profile".to_string());
            return outcome;
        }
    };
    for source in sources {
        match import_one(source, &store, path) {
            Ok(visits) => outcome.visits += visits,
            Err(error) => {
                log::warn!("could not import {}: {error}", source.dir.display());
                outcome.failed.push(source.label.clone());
            }
        }
    }
    outcome
}

/// Copies visits from each source. Slow on a long history, so keep it off the
/// main thread.
pub fn import(sources: &[Source]) -> Outcome {
    match store_path() {
        Some(path) => import_into(sources, &path),
        None => Outcome {
            failed: vec!["any profile".to_string()],
            ..Default::default()
        },
    }
}

/// A page from history that came as a list rather than a database, as
/// Safari's export has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Visited {
    pub url: String,
    pub title: String,
    pub visit_count: i64,
    /// When it was visited, in milliseconds since the Unix epoch. Safari's
    /// export has only the last visit of each page.
    pub times: Vec<i64>,
}

/// Puts pages from a list in Orbit's history, all of them or none, and says
/// how many visits were new. Visits Orbit has already are skipped, so
/// importing the same list again adds nothing.
pub(super) fn import_visited_into(
    profile: &str,
    visited: &[Visited],
    path: &Path,
) -> Result<usize, String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).ok();
    }
    let store = open_store(path).map_err(|error| error.to_string())?;
    let imported = (|| -> rusqlite::Result<usize> {
        let transaction = store.unchecked_transaction()?;
        let mut page = transaction.prepare(
            "INSERT INTO pages (profile, url, title, visit_count, typed_count, last_visit)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)
             ON CONFLICT (profile, url) DO UPDATE SET
                title = CASE WHEN excluded.title = '' THEN title ELSE excluded.title END,
                visit_count = max(visit_count, excluded.visit_count),
                last_visit = max(last_visit, excluded.last_visit)
             RETURNING id",
        )?;
        // Transition 0 is a link: the list does not say how each page was reached.
        let mut visit = transaction.prepare(
            "INSERT OR IGNORE INTO visits (page, visited_at, transition) VALUES (?1, ?2, 0)",
        )?;
        let mut visits = 0;
        for entry in visited {
            let Some(&last) = entry.times.iter().max() else {
                continue;
            };
            let id: i64 = page.query_row(
                params![profile, entry.url, entry.title, entry.visit_count, last],
                |row| row.get(0),
            )?;
            for time in &entry.times {
                visits += visit.execute(params![id, time])?;
            }
        }
        drop((page, visit));
        transaction.commit()?;
        Ok(visits)
    })();
    imported.map_err(|error| error.to_string())
}

/// Puts pages from a list in the history of an Orbit profile. Slow on a long
/// list, so keep it off the main thread.
pub fn import_visited(profile: &str, visited: &[Visited]) -> Result<usize, String> {
    let path = store_path().ok_or_else(|| "there is nowhere to keep history".to_string())?;
    import_visited_into(profile, visited, &path)
}

/// `%` and `_` mean something to LIKE. Typed, they mean themselves.
fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// A page from imported history, for the command bar to rank with the rest.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub visits: u32,
    pub typed: u32,
    /// Milliseconds since the epoch.
    pub last_visit: i64,
}

pub(super) fn search_in(
    path: &Path,
    profile: &str,
    query: &str,
    limit: usize,
) -> rusqlite::Result<Vec<Page>> {
    let store = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let needle = like_escape(query);
    // Addresses that start with what was typed first, then the most typed
    // and most visited. With nothing typed, the most recent.
    let mut statement = store.prepare(
        "SELECT url, title, visit_count, typed_count, last_visit FROM pages
         WHERE profile = ?3
            AND (url LIKE '%' || ?1 || '%' ESCAPE '\\' OR title LIKE '%' || ?1 || '%' ESCAPE '\\')
         ORDER BY
            CASE WHEN ?1 = '' THEN last_visit END DESC,
            url LIKE 'https://' || ?1 || '%' ESCAPE '\\'
                OR url LIKE 'https://www.' || ?1 || '%' ESCAPE '\\'
                OR url LIKE 'http://' || ?1 || '%' ESCAPE '\\'
                OR url LIKE 'http://www.' || ?1 || '%' ESCAPE '\\' DESC,
            typed_count DESC,
            visit_count DESC,
            last_visit DESC
         LIMIT ?2",
    )?;
    let count = |value: i64| u32::try_from(value.max(0)).unwrap_or(u32::MAX);
    let rows = statement.query_map(params![needle, limit as i64, profile], |row| {
        Ok(Page {
            url: row.get(0)?,
            title: row.get(1)?,
            visits: count(row.get(2)?),
            typed: count(row.get(3)?),
            last_visit: row.get(4)?,
        })
    })?;
    rows.collect()
}

/// What imported history has for `query` in a profile, best first. An empty
/// query gives the most recent pages. Nothing if nothing was ever imported.
pub fn search(profile: &str, query: &str, limit: usize) -> Vec<Page> {
    let Some(path) = store_path().filter(|path| path.is_file()) else {
        return Vec::new();
    };
    search_in(&path, profile, query, limit).unwrap_or_else(|error| {
        log::warn!("could not search imported history: {error}");
        Vec::new()
    })
}

/// Forgets a profile's visits from the last `span`, or all its visits without
/// a span, along with pages that have none left.
pub fn clear_within(profile: &str, span: Option<Duration>) {
    let Some(path) = store_path().filter(|path| path.is_file()) else {
        return;
    };
    let since = span.map_or(i64::MIN, |span| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        now.saturating_sub(span).as_millis() as i64
    });
    if let Err(error) = clear_in(&path, profile, since) {
        log::warn!("could not clear history: {error}");
    }
}

/// Forgets one page in a profile. Another profile that visited it keeps its
/// own.
pub fn forget_url(profile: &str, url: &str) {
    let Some(path) = store_path().filter(|path| path.is_file()) else {
        return;
    };
    if let Err(error) = forget_in(&path, profile, url) {
        log::warn!("could not forget a page: {error}");
    }
}

fn forget_in(path: &Path, profile: &str, url: &str) -> rusqlite::Result<()> {
    let store = open_store(path)?;
    let transaction = store.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM visits
         WHERE page IN (SELECT id FROM pages WHERE profile = ?1 AND url = ?2)",
        params![profile, url],
    )?;
    transaction.execute(
        "DELETE FROM pages WHERE profile = ?1 AND url = ?2",
        params![profile, url],
    )?;
    transaction.commit()
}

fn clear_in(path: &Path, profile: &str, since: i64) -> rusqlite::Result<()> {
    let store = open_store(path)?;
    let transaction = store.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM visits WHERE visited_at >= ?2
         AND page IN (SELECT id FROM pages WHERE profile = ?1)",
        params![profile, since],
    )?;
    transaction.execute(
        "DELETE FROM pages WHERE profile = ?1 AND last_visit >= ?2
         AND id NOT IN (SELECT page FROM visits)",
        params![profile, since],
    )?;
    transaction.execute(
        "UPDATE pages SET last_visit = (SELECT max(visited_at) FROM visits WHERE page = pages.id)
         WHERE profile = ?1 AND last_visit >= ?2",
        params![profile, since],
    )?;
    transaction.commit()?;
    // Deleted rows otherwise stay readable in the file.
    store.execute_batch("VACUUM")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_keeps_older_visits_and_other_profiles_history() {
        let main = crate::extensions::MAIN_PROFILE;
        let scratch = Scratch::new("clear");
        let path = scratch.0.join("store.sqlite");
        let store = open_store(&path).unwrap();
        store
            .execute_batch(
                "INSERT INTO pages VALUES
                    (1, '', 'https://old.example/', 'Old', 1, 0, 100),
                    (2, '', 'https://new.example/', 'New', 1, 0, 900),
                    (3, '', 'https://both.example/', 'Both', 2, 0, 500),
                    (4, 'profile-work', 'https://new.example/', 'Work', 2, 0, 950),
                    (5, 'profile-work', 'https://unvisited.example/', 'No visits imported', 1, 0, 900);
                 INSERT INTO visits VALUES
                    (1, 100, 0), (2, 900, 0), (3, 100, 0), (3, 500, 0), (4, 900, 0);",
            )
            .unwrap();
        drop(store);
        let work_pages = || search_in(&path, "profile-work", "", 5).unwrap();
        let before = work_pages();
        clear_in(&path, main, 500).unwrap();
        assert!(search_in(&path, main, "new.example", 5).unwrap().is_empty());
        assert_eq!(search_in(&path, main, "old.example", 5).unwrap().len(), 1);
        assert_eq!(
            search_in(&path, main, "both.example", 5).unwrap()[0].last_visit,
            100
        );
        assert_eq!(work_pages(), before);
        clear_in(&path, main, i64::MIN).unwrap();
        assert!(search_in(&path, main, "", 5).unwrap().is_empty());
        assert_eq!(work_pages(), before);
        assert_eq!(count(&path, "visits"), 1);
    }

    #[test]
    fn forgetting_a_page_keeps_the_other_profiles_visits_to_it() {
        let main = crate::extensions::MAIN_PROFILE;
        let scratch = Scratch::new("forget");
        let path = scratch.0.join("store.sqlite");
        let store = open_store(&path).unwrap();
        store
            .execute(
                "INSERT INTO pages VALUES
                    (1, ?1, 'https://shared.example/', 'Shared', 1, 0, 100),
                    (2, ?1, 'https://kept.example/', 'Kept', 1, 0, 100),
                    (3, 'profile-work', 'https://shared.example/', 'Shared', 1, 0, 200)",
                [main],
            )
            .unwrap();
        store
            .execute_batch("INSERT INTO visits VALUES (1, 100, 0), (2, 100, 0), (3, 200, 0);")
            .unwrap();
        drop(store);
        let work_pages = || search_in(&path, "profile-work", "", 5).unwrap();
        let before = work_pages();
        forget_in(&path, main, "https://shared.example/").unwrap();
        let left = search_in(&path, main, "", 5).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].url, "https://kept.example/");
        assert_eq!(work_pages(), before);
        assert_eq!(count(&path, "visits"), 2);
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "orbit-import-history-{name}-{}",
                std::process::id()
            ));
            fs::remove_dir_all(&dir).ok();
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> PathBuf {
            self.0.join("Orbit/Imported History.sqlite")
        }

        /// A database laid out as Chromium's, with these pages and visits.
        fn browser_profile(&self, name: &str, setup: &str) -> Source {
            let dir = self.0.join(name);
            fs::create_dir_all(&dir).unwrap();
            let history = Connection::open(dir.join("History")).unwrap();
            history
                .execute_batch(
                    "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT, title TEXT,
                        visit_count INTEGER, typed_count INTEGER, last_visit_time INTEGER,
                        hidden INTEGER);
                     CREATE TABLE visits (id INTEGER PRIMARY KEY, url INTEGER,
                        visit_time INTEGER, from_visit INTEGER, transition INTEGER);",
                )
                .unwrap();
            history.execute_batch(setup).unwrap();
            Source {
                profile: if name == "Default" {
                    "main".into()
                } else {
                    name.to_string()
                },
                dir,
                label: name.to_string(),
                firefox: false,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    /// 2021-01-01 00:00:00 UTC, in Chromium's microseconds.
    const JAN_2021: i64 = 13_253_932_800_000_000;
    /// The same moment in Unix milliseconds.
    const JAN_2021_UNIX_MS: i64 = 1_609_459_200_000;

    fn sample() -> String {
        format!(
            "INSERT INTO urls VALUES
                (1, 'https://example.com/a', 'Example', 3, 1, {JAN_2021}, 0),
                (2, 'https://hidden.example/', 'Redirect', 1, 0, {JAN_2021}, 1),
                (3, 'chrome://settings/', 'Settings', 1, 0, {JAN_2021}, 0);
             INSERT INTO visits VALUES
                (1, 1, {JAN_2021}, 0, 805306368),
                (2, 1, {later}, 0, 805306369),
                (3, 1, {subframe}, 0, 3);",
            later = JAN_2021 + 1_000_000,
            subframe = JAN_2021 + 2_000_000,
        )
    }

    fn count(store: &Path, table: &str) -> i64 {
        Connection::open(store)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn visits_keep_their_times_and_hidden_pages_stay_out() {
        let scratch = Scratch::new("times");
        let source = scratch.browser_profile("Default", &sample());
        let outcome = import_into(&[source], &scratch.store());
        assert_eq!(
            outcome,
            Outcome {
                visits: 2,
                failed: Vec::new()
            }
        );
        let store = Connection::open(scratch.store()).unwrap();
        let (url, last): (String, i64) = store
            .query_row("SELECT url, last_visit FROM pages", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(url, "https://example.com/a");
        assert_eq!(last, JAN_2021_UNIX_MS);
        assert_eq!(count(&scratch.store(), "pages"), 1);
        let first: i64 = store
            .query_row("SELECT min(visited_at) FROM visits", [], |row| row.get(0))
            .unwrap();
        assert_eq!(first, JAN_2021_UNIX_MS);
    }

    #[test]
    fn importing_again_adds_only_what_is_new() {
        let scratch = Scratch::new("again");
        let source = scratch.browser_profile("Default", &sample());
        import_into(std::slice::from_ref(&source), &scratch.store());
        let again = import_into(std::slice::from_ref(&source), &scratch.store());
        assert_eq!(again.visits, 0);
        assert_eq!(count(&scratch.store(), "visits"), 2);

        let history = Connection::open(source.dir.join("History")).unwrap();
        history
            .execute_batch(&format!(
                "INSERT INTO visits VALUES (4, 1, {}, 0, 805306368)",
                JAN_2021 + 9_000_000
            ))
            .unwrap();
        drop(history);
        let more = import_into(&[source], &scratch.store());
        assert_eq!(more.visits, 1);
    }

    #[test]
    fn each_profile_keeps_its_own_pages() {
        let scratch = Scratch::new("profiles");
        let main = scratch.browser_profile("Default", &sample());
        let work = scratch.browser_profile("Work", &sample());
        import_into(&[main, work], &scratch.store());
        assert_eq!(count(&scratch.store(), "pages"), 2);
        assert_eq!(count(&scratch.store(), "visits"), 4);
    }

    #[test]
    fn a_bad_profile_leaves_the_others_and_what_was_there() {
        let scratch = Scratch::new("bad");
        let good = scratch.browser_profile("Default", &sample());
        import_into(std::slice::from_ref(&good), &scratch.store());

        let bad = scratch.0.join("Bad");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join("History"), "this is not a database").unwrap();
        let outcome = import_into(
            &[
                Source {
                    profile: "bad".into(),
                    dir: bad,
                    label: "Bad".into(),
                    firefox: false,
                },
                good,
            ],
            &scratch.store(),
        );
        assert_eq!(outcome.failed, ["Bad"]);
        assert_eq!(count(&scratch.store(), "visits"), 2);
    }

    #[test]
    fn a_failure_halfway_through_keeps_nothing_of_that_profile() {
        let scratch = Scratch::new("halfway");
        // Pages go in first; a visits table Orbit can't read then fails it.
        let source = scratch.browser_profile("Default", &(sample() + "DROP TABLE visits;"));
        let outcome = import_into(&[source], &scratch.store());
        assert_eq!(outcome.failed, ["Default"]);
        assert_eq!(count(&scratch.store(), "pages"), 0);
    }

    #[test]
    fn the_other_browsers_files_are_not_touched_and_no_copy_stays_behind() {
        let scratch = Scratch::new("untouched");
        let source = scratch.browser_profile("Default", &sample());
        let before = fs::read(source.dir.join("History")).unwrap();
        import_into(std::slice::from_ref(&source), &scratch.store());
        assert_eq!(fs::read(source.dir.join("History")).unwrap(), before);
        let left: Vec<_> = fs::read_dir(scratch.store().parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".import"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_database_the_browser_holds_locked_can_still_be_read() {
        let scratch = Scratch::new("locked");
        let source = scratch.browser_profile("Default", &sample());
        let arc = Connection::open(source.dir.join("History")).unwrap();
        arc.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        let outcome = import_into(std::slice::from_ref(&source), &scratch.store());
        assert_eq!(outcome.visits, 2);
        arc.execute_batch("ROLLBACK;").unwrap();
    }

    #[test]
    fn the_bar_finds_addresses_that_start_with_what_was_typed_first() {
        let scratch = Scratch::new("search");
        let source = scratch.browser_profile(
            "Default",
            &format!(
                "INSERT INTO urls VALUES
                    (1, 'https://blog.example/github', 'About GitHub', 90, 9, {JAN_2021}, 0),
                    (2, 'https://www.github.com/', 'GitHub', 5, 1, {JAN_2021}, 0),
                    (3, 'https://github.io/', 'Pages', 2, 0, {JAN_2021}, 0),
                    (4, 'https://other.example/', 'Other', 500, 50, {JAN_2021}, 0);"
            ),
        );
        import_into(&[source], &scratch.store());
        let found = search_in(&scratch.store(), "main", "github", 3).unwrap();
        let urls: Vec<_> = found.iter().map(|page| page.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://www.github.com/",
                "https://github.io/",
                "https://blog.example/github"
            ]
        );
        assert_eq!(found[0].title, "GitHub");
        assert!(search_in(&scratch.store(), "main", "nothing", 3)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn wildcards_typed_in_the_bar_mean_themselves() {
        let scratch = Scratch::new("wild");
        let source = scratch.browser_profile(
            "Default",
            &format!(
                "INSERT INTO urls VALUES (1, 'https://a.example/', 'A', 1, 0, {JAN_2021}, 0);"
            ),
        );
        import_into(&[source], &scratch.store());
        assert!(search_in(&scratch.store(), "main", "%", 3)
            .unwrap()
            .is_empty());
        assert!(search_in(&scratch.store(), "main", "_", 3)
            .unwrap()
            .is_empty());
        assert_eq!(
            search_in(&scratch.store(), "main", "a.exam", 3)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn each_profile_searches_only_its_own_pages() {
        let scratch = Scratch::new("own");
        let main = scratch.browser_profile("Default", &sample());
        import_into(&[main], &scratch.store());
        assert_eq!(
            search_in(&scratch.store(), "main", "example", 5)
                .unwrap()
                .len(),
            1
        );
        assert!(search_in(&scratch.store(), "Work", "example", 5)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn nothing_typed_brings_the_most_recent_pages() {
        let scratch = Scratch::new("recent");
        let source = scratch.browser_profile(
            "Default",
            &format!(
                "INSERT INTO urls VALUES
                    (1, 'https://old.example/', 'Old', 90, 9, {JAN_2021}, 0),
                    (2, 'https://new.example/', 'New', 1, 0, {}, 0);",
                JAN_2021 + 5_000_000
            ),
        );
        import_into(&[source], &scratch.store());
        let found = search_in(&scratch.store(), "main", "", 5).unwrap();
        let urls: Vec<_> = found.iter().map(|page| page.url.as_str()).collect();
        assert_eq!(urls, ["https://new.example/", "https://old.example/"]);
        assert_eq!(found[1].visits, 90);
    }
}
