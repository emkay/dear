//! Fetching feeds and storing the results.
//!
//! Network I/O and parsing happen on worker threads; results are sent back
//! over a channel so that all database writes stay on the main thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use anyhow::{Result, anyhow};

use crate::db::Db;
use crate::feed::{self, Fetcher, ParsedFeed};
use crate::model::Feed;
use crate::plugin::Registry;

pub struct Done {
    pub feed: Feed,
    pub result: Result<ParsedFeed>,
}

pub struct Refresher {
    fetcher: Arc<dyn Fetcher>,
    tx: Sender<Done>,
    pub rx: Receiver<Done>,
}

impl Refresher {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        let (tx, rx) = channel();
        Self { fetcher, tx, rx }
    }

    /// Fetch `feed` on a new thread. Exactly one `Done` is always sent back,
    /// even if fetching or parsing panics.
    pub fn spawn(&self, feed: Feed) {
        let fetcher = Arc::clone(&self.fetcher);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| fetch(&*fetcher, &feed.url)))
                .unwrap_or_else(|_| Err(anyhow!("fetch panicked")));
            // Receiver gone means the app is shutting down; nothing to do.
            let _ = tx.send(Done { feed, result });
        });
    }
}

fn fetch(fetcher: &dyn Fetcher, url: &str) -> Result<ParsedFeed> {
    feed::parse(&fetcher.fetch(url)?, url)
}

/// Store the result of fetching `feed`: run plugins, insert new entries and
/// record the fetch time or error.
///
/// Returns `Ok(None)` if the feed was deleted or its URL changed while the
/// fetch was in flight; the result is then stale and is dropped. A fetch
/// error is recorded on the feed and returned.
pub fn store(
    db: &mut Db,
    plugins: &Registry,
    feed: &Feed,
    result: Result<ParsedFeed>,
) -> Result<Option<usize>> {
    if db
        .feed(feed.id)?
        .is_none_or(|current| current.url != feed.url)
    {
        return Ok(None);
    }
    match result {
        Ok(parsed) => {
            let mut entries = parsed.entries;
            plugins.entries_fetched(feed, &mut entries);
            let n = db.insert_entries(feed.id, &entries)?;
            db.record_fetch(feed.id, parsed.title.as_deref(), None)?;
            Ok(Some(n))
        }
        Err(e) => {
            db.record_fetch(feed.id, None, Some(&format!("{e:#}")))?;
            Err(e)
        }
    }
}

/// Fetch and store one feed synchronously. Returns the number of new entries.
pub fn refresh_feed(
    db: &mut Db,
    fetcher: &dyn Fetcher,
    plugins: &Registry,
    feed: &Feed,
) -> Result<usize> {
    let result = fetch(fetcher, &feed.url);
    Ok(store(db, plugins, feed, result)?.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::SAMPLE_RSS;
    use std::time::Duration;

    struct Static;
    impl Fetcher for Static {
        fn fetch(&self, url: &str) -> Result<Vec<u8>> {
            match url {
                "bad" => anyhow::bail!("404"),
                "panic" => panic!("parser bug"),
                _ => Ok(SAMPLE_RSS.as_bytes().to_vec()),
            }
        }
    }

    #[test]
    fn sync_refresh_applies_plugins() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("good", "").unwrap();
        let plugins = Registry::from_names(&["strip-tracking".into()]).unwrap();
        assert_eq!(refresh_feed(&mut db, &Static, &plugins, &feed).unwrap(), 2);
        assert_eq!(refresh_feed(&mut db, &Static, &plugins, &feed).unwrap(), 0);
        let entries = db.entries_for_feed(feed.id).unwrap();
        assert!(
            entries
                .iter()
                .all(|e| !e.link.as_deref().unwrap().contains("utm_"))
        );
    }

    #[test]
    fn sync_refresh_records_error() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("bad", "").unwrap();
        assert!(refresh_feed(&mut db, &Static, &Registry::default(), &feed).is_err());
        assert!(db.feed(feed.id).unwrap().unwrap().last_error.is_some());
    }

    #[test]
    fn stale_results_are_dropped() {
        let mut db = Db::open_in_memory().unwrap();
        let plugins = Registry::default();
        let parsed = || fetch(&Static, "good");

        let deleted = db.add_feed("good", "").unwrap();
        db.delete_feed(deleted.id).unwrap();
        assert_eq!(store(&mut db, &plugins, &deleted, parsed()).unwrap(), None);

        let edited = db.add_feed("old-url", "").unwrap();
        db.update_feed(edited.id, "new-url", "").unwrap();
        assert_eq!(store(&mut db, &plugins, &edited, parsed()).unwrap(), None);
        assert_eq!(db.stats().unwrap().entries, 0);
    }

    #[test]
    fn background_refresh() {
        let r = Refresher::new(Arc::new(Static));
        let db = Db::open_in_memory().unwrap();
        for url in ["good", "bad", "panic"] {
            r.spawn(db.add_feed(url, "").unwrap());
        }
        let mut ok = 0;
        for _ in 0..3 {
            let done = r.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            ok += usize::from(done.result.is_ok());
        }
        assert_eq!(ok, 1);
    }
}
