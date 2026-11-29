//! Fetching feeds and storing the results.
//!
//! A fixed pool of worker threads fetches and parses feeds, with at most
//! one request per host at a time. Results come back over a channel so all
//! database writes stay on the caller's thread.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, TimeDelta, Utc};

use crate::db::Db;
use crate::feed::{self, Fetcher, ParsedFeed, Request, Response, Status};
use crate::keywords;
use crate::model::{Feed, Suggestion};
use crate::plugin::Registry;
use crate::tagging::{Subject, Tagger};

pub type FetchResult = Result<Response<ParsedFeed>>;

/// How long a deleted entry is remembered, at least, after which it is
/// forgotten once its feed no longer lists it.
const TOMBSTONE_AGE: TimeDelta = TimeDelta::days(30);

/// Most article pages fetched for one feed refresh.
pub const MAX_PAGES: usize = 20;

/// How long a host that throttles a request (429 / 503) gets no more, when
/// it doesn't say (`Retry-After`), and the most it can ask for.
const HOST_BACKOFF: Duration = Duration::from_secs(15 * 60);
const MAX_HOST_BACKOFF: Duration = Duration::from_secs(24 * 3600);

/// An article page to fetch for a new entry (for plugins that want pages).
#[derive(Debug, Clone, PartialEq)]
pub struct PageJob {
    pub entry_id: i64,
    pub url: String,
    /// The feed linking to it, which decides whether the page may be on a
    /// private address (see `feed::Request`).
    pub feed_url: String,
}

enum Kind {
    Feed(Feed),
    Page(PageJob),
}

/// A queued job and the host it's counted against (computed once, so the
/// scheduler doesn't re-parse every URL on every wakeup).
struct Job {
    host: String,
    kind: Kind,
}

/// A finished job: exactly one per `spawn` / `spawn_page`.
pub enum Done {
    Feed {
        feed: Box<Feed>,
        result: FetchResult,
    },
    /// Tags that plugins found on the page.
    Page {
        job: PageJob,
        result: Result<Vec<Suggestion>>,
    },
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    busy_hosts: HashMap<String, usize>,
    /// Hosts that throttled a request, and until when their feeds and
    /// pages are skipped. Jobs queued after the throttled response are
    /// skipped too, not just those waiting.
    throttled: HashMap<String, Instant>,
    closed: bool,
}

impl Queue {
    /// How long jobs for `host` are still skipped at `now`, if they are.
    /// Forgets expired hosts.
    fn throttled_for(&mut self, host: &str, now: Instant) -> Option<Duration> {
        match self.throttled.get(host) {
            Some(&until) if until > now => Some(until - now),
            Some(_) => {
                self.throttled.remove(host);
                None
            }
            None => None,
        }
    }

    fn throttle(&mut self, host: &str, now: Instant, retry_after: Option<Duration>) {
        let wait = retry_after.unwrap_or(HOST_BACKOFF).min(MAX_HOST_BACKOFF);
        self.throttled.insert(host.to_string(), now + wait);
    }
}

struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
    /// Requests in flight per host. Many feeds can share a host (YouTube,
    /// Substack, GitHub); hitting it with several at once is how readers get
    /// rate limited.
    per_host: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        // Workers never panic while holding the lock (fetching happens
        // outside it), so a poisoned lock still holds consistent data.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host a URL is fetched from, for the per-host limit.
pub fn host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_else(|| url.to_string())
}

pub struct Refresher {
    shared: Arc<Shared>,
    rx: Receiver<Done>,
}

impl Refresher {
    /// Start `workers` fetch threads, sending at most `per_host` requests
    /// to any one host at a time (both at least one). `plugins` read the
    /// article pages fetched for them.
    pub fn new(
        fetcher: Arc<dyn Fetcher>,
        plugins: Arc<Registry>,
        workers: usize,
        per_host: usize,
    ) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            changed: Condvar::new(),
            per_host: per_host.max(1),
        });
        let (tx, rx) = channel();
        for i in 0..workers.max(1) {
            let (shared, fetcher, plugins, tx) = (
                Arc::clone(&shared),
                Arc::clone(&fetcher),
                Arc::clone(&plugins),
                tx.clone(),
            );
            thread::Builder::new()
                .name(format!("dear-fetch-{i}"))
                .spawn(move || worker(&shared, &*fetcher, &plugins, &tx))
                .expect("spawning a fetch thread");
        }
        Self { shared, rx }
    }

    /// Queue `feed` for fetching. Exactly one `Done` comes back for it.
    pub fn spawn(&self, feed: Feed) {
        self.push(Job {
            host: host(&feed.url),
            kind: Kind::Feed(feed),
        });
    }

    /// Queue an article page. Feeds always go first. Exactly one `Done`
    /// comes back for it.
    pub fn spawn_page(&self, job: PageJob) {
        self.push(Job {
            host: host(&job.url),
            kind: Kind::Page(job),
        });
    }

    fn push(&self, job: Job) {
        self.shared.lock().pending.push_back(job);
        self.shared.changed.notify_all();
    }

    /// A finished fetch, if any, without waiting.
    pub fn try_recv(&self) -> Option<Done> {
        self.rx.try_recv().ok()
    }

    /// Wait for the next finished fetch.
    pub fn recv(&self) -> Option<Done> {
        self.rx.recv().ok()
    }
}

impl Drop for Refresher {
    fn drop(&mut self) {
        // Idle workers exit; busy ones finish their request (bounded by the
        // HTTP timeout) and exit. They are not joined, so quitting is instant.
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
    }
}

/// The next job a worker should take: the first feed whose host has room,
/// else the first page whose host has room.
fn next_job(
    pending: &VecDeque<Job>,
    busy: &HashMap<String, usize>,
    per_host: usize,
) -> Option<usize> {
    let free = |j: &Job| busy.get(&j.host).copied().unwrap_or(0) < per_host;
    pending
        .iter()
        .position(|j| matches!(j.kind, Kind::Feed(_)) && free(j))
        .or_else(|| pending.iter().position(free))
}

/// A page fetch the server throttled (429 / 503).
#[derive(Debug)]
struct Throttled {
    retry_after: Option<Duration>,
}

impl std::fmt::Display for Throttled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server asked us to slow down")
    }
}

impl std::error::Error for Throttled {}

fn worker(shared: &Shared, fetcher: &dyn Fetcher, plugins: &Registry, tx: &Sender<Done>) {
    loop {
        let job = {
            let mut queue = shared.lock();
            loop {
                if queue.closed {
                    return;
                }
                let next = next_job(&queue.pending, &queue.busy_hosts, shared.per_host);
                if let Some(i) = next {
                    let job = queue.pending.remove(i).expect("index from position");
                    if let Some(wait) = queue.throttled_for(&job.host, Instant::now()) {
                        // Reported back without a request; look for more
                        // work. A feed is throttled like the one that was
                        // (so it waits for the host too).
                        let skipped = match job.kind {
                            Kind::Feed(feed) => Done::Feed {
                                result: Ok(Response {
                                    status: Status::Throttled {
                                        retry_after: Some(wait),
                                    },
                                    url: feed.url.clone(),
                                    permanent: true,
                                }),
                                feed: Box::new(feed),
                            },
                            Kind::Page(page) => Done::Page {
                                job: page,
                                result: Err(anyhow!("skipped: {} asked us to slow down", job.host)),
                            },
                        };
                        if tx.send(skipped).is_err() {
                            return; // nobody is listening any more
                        }
                        continue;
                    }
                    *queue.busy_hosts.entry(job.host.clone()).or_default() += 1;
                    break job;
                }
                queue = shared
                    .changed
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let host = job.host;
        let done = match job.kind {
            Kind::Feed(feed) => Done::Feed {
                result: catch_unwind(AssertUnwindSafe(|| fetch(fetcher, plugins, &feed)))
                    .unwrap_or_else(|_| Err(anyhow!("fetch panicked"))),
                feed: Box::new(feed),
            },
            Kind::Page(job) => Done::Page {
                result: catch_unwind(AssertUnwindSafe(|| page_tags(fetcher, plugins, &job)))
                    .unwrap_or_else(|_| Err(anyhow!("fetch panicked"))),
                job,
            },
        };
        let throttled = match &done {
            Done::Page { result: Err(e), .. } => {
                e.downcast_ref::<Throttled>().map(|t| t.retry_after)
            }
            Done::Feed {
                result:
                    Ok(Response {
                        status: Status::Throttled { retry_after },
                        ..
                    }),
                ..
            } => Some(*retry_after),
            _ => None,
        };
        {
            let mut queue = shared.lock();
            if let Some(n) = queue.busy_hosts.get_mut(&host) {
                *n -= 1;
                if *n == 0 {
                    queue.busy_hosts.remove(&host);
                }
            }
            // A host that throttles gets no more requests for a while;
            // skipped jobs still report back.
            if let Some(retry_after) = throttled {
                queue.throttle(&host, Instant::now(), retry_after);
            }
        }
        shared.changed.notify_all();
        if tx.send(done).is_err() {
            return; // nobody is listening any more
        }
    }
}

/// Fetch an article page (see `feed::Request::page_of`) and let plugins
/// read it.
fn page_tags(fetcher: &dyn Fetcher, plugins: &Registry, job: &PageJob) -> Result<Vec<Suggestion>> {
    let request = Request {
        url: &job.url,
        page_of: Some(&job.feed_url),
        ..Request::default()
    };
    let html = match fetcher.fetch(&request)?.status {
        Status::Ok { body, .. } => String::from_utf8_lossy(&body).into_owned(),
        Status::Throttled { retry_after } => return Err(Throttled { retry_after }.into()),
        _ => bail!("no page"),
    };
    let mut out = Vec::new();
    plugins.on_page(&job.url, &html, &mut out);
    Ok(out)
}

/// Fetch `feed` (conditionally, using its stored validators) and parse it.
fn fetch(fetcher: &dyn Fetcher, plugins: &Registry, feed: &Feed) -> FetchResult {
    let request = Request {
        url: &feed.url,
        etag: feed.etag.as_deref(),
        last_modified: feed.last_modified.as_deref(),
        page_of: None,
    };
    fetcher.fetch(&request)?.try_map(|bytes, url| {
        let mut parsed = feed::parse(&bytes, url)?;
        // Plugins first, so words are counted in what gets stored. Counting
        // words is the expensive part of keyword suggestions; do it here,
        // off the UI thread.
        plugins.entries_fetched(feed, &mut parsed.entries);
        for e in &mut parsed.entries {
            e.analysis = keywords::analyze(&e.title, &e.content);
        }
        Ok(parsed)
    })
}

/// What a fetch did to a feed.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Updated {
        new: usize,
    },
    NotModified,
    /// HTTP 410; the feed is no longer refreshed automatically.
    Gone,
    /// Failed or throttled; not retried automatically before `retry_at`.
    Failed {
        error: String,
        retry_at: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub outcome: Outcome,
    /// The feed permanently moved, and its stored URL was updated.
    pub moved_to: Option<String>,
    /// Pages of new entries to fetch, if a plugin wants them.
    pub pages: Vec<PageJob>,
}

impl Report {
    /// Whether this is worth telling the user about unprompted: anything
    /// but "fetched, nothing new".
    pub fn is_news(&self) -> bool {
        self.moved_to.is_some()
            || !matches!(
                self.outcome,
                Outcome::NotModified | Outcome::Updated { new: 0 }
            )
    }

    /// A short description for the status line or CLI output.
    pub fn describe(&self) -> String {
        let mut text = match &self.outcome {
            Outcome::Updated { new } => format!("{new} new"),
            Outcome::NotModified => "no changes".to_string(),
            Outcome::Gone => "gone (HTTP 410); no longer refreshed automatically".to_string(),
            Outcome::Failed { error, retry_at } => {
                let at = retry_at.with_timezone(&Local);
                let when = if *retry_at - Utc::now() < TimeDelta::hours(24) {
                    at.format("%H:%M")
                } else {
                    at.format("%Y-%m-%d %H:%M")
                };
                format!("{error}; next try after {when}")
            }
        };
        if let Some(url) = &self.moved_to {
            text.push_str(&format!("; moved to {url}"));
        }
        text
    }
}

/// How long to wait after the `failures`-th consecutive failure: 5 minutes,
/// doubling, at most a day.
fn backoff(failures: i64) -> TimeDelta {
    let doublings = u32::try_from(failures.clamp(1, 10) - 1).unwrap_or(0);
    (TimeDelta::minutes(5) * 2_i32.pow(doublings)).min(TimeDelta::days(1))
}

/// Store the result of fetching `feed`: insert new entries (after
/// plugins), update validators, follow permanent moves, mark the feed gone,
/// or record a failure with its backoff.
///
/// Returns `Ok(None)` if the feed was deleted or its URL changed while the
/// fetch was in flight; the result is then stale and is dropped. Errors are
/// database errors only: fetch failures are a [`Outcome::Failed`] report.
pub fn store(
    db: &mut Db,
    plugins: &Registry,
    tagger: &Tagger,
    feed: &Feed,
    result: FetchResult,
    now: DateTime<Utc>,
) -> Result<Option<Report>> {
    let Some(current) = db.feed(feed.id)?.filter(|c| c.url == feed.url) else {
        return Ok(None);
    };
    let failed = |db: &Db, error: String, at_least: Option<TimeDelta>| -> Result<Outcome> {
        let wait = backoff(current.failures + 1).max(at_least.unwrap_or_default());
        let retry_at = now + wait;
        db.record_failure(feed.id, &error, retry_at)?;
        Ok(Outcome::Failed { error, retry_at })
    };
    let response = match result {
        Ok(response) => response,
        Err(e) => {
            let outcome = failed(db, format!("{e:#}"), None)?;
            return Ok(Some(Report {
                outcome,
                moved_to: None,
                pages: Vec::new(),
            }));
        }
    };
    let moved_to = response.moved_to(&feed.url).map(str::to_string);
    let mut pages = Vec::new();
    let outcome = match response.status {
        Status::Ok {
            body,
            etag,
            last_modified,
        } => {
            let entries = body.entries;
            let new_entries = db.insert_new_entries(feed.id, &entries)?;
            let is_new: std::collections::HashSet<usize> = new_entries.iter().copied().collect();
            let new = new_entries.len();
            // New entries' terms were stored with them, so a word shared by
            // two new entries already counts as shared.
            let uses_terms = tagger.uses_terms();
            let docs = db.keyword_docs()?;
            let model = if tagger.max_learned() > 0 && !new_entries.is_empty() {
                Some(tagger.model(db)?)
            } else {
                None
            };
            let known = if uses_terms && !new_entries.is_empty() {
                tagger.known(&db.tags_in_use()?)
            } else {
                Default::default()
            };
            let boilerplate = |text: &str| db.is_boilerplate(feed.id, text).unwrap_or(false);
            // Suggest tags for every listed entry, not just new ones, so
            // entries stored before a rule or category existed catch up.
            // Keywords only for new entries; `dear retag` covers the rest.
            let mut suggestions: Vec<(&str, Vec<_>)> = Vec::new();
            for (i, e) in entries.iter().enumerate() {
                let subject = Subject::new(feed, e);
                let mut s = tagger.suggest(&subject);
                plugins.suggest_tags(feed, e, &mut s);
                if uses_terms && is_new.contains(&i) {
                    // Entries a test (or plugin) stored without the worker.
                    let analysed;
                    let analysis = if e.analysis.terms.is_empty() {
                        analysed = keywords::analyze(&e.title, &e.content);
                        &analysed
                    } else {
                        &e.analysis
                    };
                    let df = db.term_dfs(analysis.terms.iter().map(|(t, _)| t.as_str()))?;
                    let lookup = |t: &str| df.get(t).copied().unwrap_or(0);
                    s.extend(tagger.keyword_suggestions(
                        &subject,
                        analysis,
                        lookup,
                        docs,
                        &known,
                        &boilerplate,
                    ));
                    if let Some(model) = &model {
                        s.extend(tagger.learned_suggestions(model, &analysis.terms, lookup, docs));
                    }
                }
                let s = tagger.finish(&feed.title, s, &[]);
                if !s.is_empty() {
                    suggestions.push((e.guid.as_str(), s));
                }
            }
            db.suggest_tags(feed.id, &suggestions)?;
            // Pages for entries that are new *now*: not a feed's whole
            // backlog on its first fetch (an OPML import would otherwise
            // mean thousands of requests), and at most MAX_PAGES at a time.
            if plugins.wants_pages() && current.last_fetched.is_some() {
                for &i in &new_entries {
                    let e = &entries[i];
                    if pages.len() == MAX_PAGES {
                        break;
                    }
                    if let (Some(link), Some(entry_id)) = (&e.link, db.entry_id(feed.id, &e.guid)?)
                        && feed::is_web_url(link)
                    {
                        pages.push(PageJob {
                            entry_id,
                            url: link.clone(),
                            feed_url: feed.url.clone(),
                        });
                    }
                }
            }
            // Deleted entries the feed has stopped listing can't come back,
            // so their tombstones can go (a month on, in case it lists them
            // again).
            let listed: std::collections::HashSet<&str> =
                entries.iter().map(|e| e.guid.as_str()).collect();
            db.forget_deleted(feed.id, &listed, now - TOMBSTONE_AGE)?;
            db.record_success(
                feed.id,
                body.title.as_deref(),
                etag.as_deref(),
                last_modified.as_deref(),
            )?;
            Outcome::Updated { new }
        }
        Status::NotModified => {
            db.record_not_modified(feed.id)?;
            Outcome::NotModified
        }
        Status::Gone => {
            db.mark_gone(feed.id, "gone (HTTP 410)")?;
            Outcome::Gone
        }
        Status::Throttled { retry_after } => {
            let at_least = retry_after.and_then(|d| TimeDelta::from_std(d).ok());
            failed(db, "server asked us to slow down".to_string(), at_least)?
        }
    };
    let ok = matches!(outcome, Outcome::Updated { .. } | Outcome::NotModified);
    let moved_to = match moved_to {
        Some(url) if ok && db.move_feed(feed.id, &url)? => Some(url),
        _ => None,
    };
    Ok(Some(Report {
        outcome,
        moved_to,
        pages,
    }))
}

/// Store tags plugins found on an article page. Returns how many were
/// added; a failed fetch or a since-deleted entry is quietly skipped (pages
/// are best effort).
pub fn store_page(
    db: &Db,
    tagger: &Tagger,
    job: &PageJob,
    result: Result<Vec<Suggestion>>,
) -> Result<usize> {
    let (Ok(suggestions), Some(entry)) = (result, db.entry(job.entry_id)?) else {
        return Ok(0);
    };
    let feed_title = db.feed(entry.feed_id)?.map(|f| f.title).unwrap_or_default();
    let suggestions = tagger.finish(&feed_title, suggestions, &[]);
    db.suggest_entry_tags(entry.id, entry.feed_id, &suggestions)
}

/// Fetch and store one feed synchronously.
pub fn refresh_feed(
    db: &mut Db,
    fetcher: &dyn Fetcher,
    plugins: &Registry,
    tagger: &Tagger,
    feed: &Feed,
) -> Result<Report> {
    let result = fetch(fetcher, plugins, feed);
    store(db, plugins, tagger, feed, result, Utc::now())?.context("feed was removed while fetching")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::SAMPLE_RSS;
    use crate::model::NewEntry;
    use crate::tagging::MODEL_STALE_AFTER;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A fetcher built from a closure.
    struct FnFetcher<F>(F);
    impl<F> Fetcher for FnFetcher<F>
    where
        F: Fn(&Request<'_>) -> Result<Response<Vec<u8>>> + Send + Sync,
    {
        fn fetch(&self, request: &Request<'_>) -> Result<Response<Vec<u8>>> {
            (self.0)(request)
        }
    }

    fn sample(request: &Request<'_>) -> Result<Response<Vec<u8>>> {
        match request.url {
            "bad" => anyhow::bail!("404"),
            "panic" => panic!("parser bug"),
            url => Ok(Response::ok(url, SAMPLE_RSS.as_bytes().to_vec())),
        }
    }

    fn with_status(url: &str, status: Status<Vec<u8>>) -> Result<Response<Vec<u8>>> {
        Ok(Response {
            status,
            url: url.to_string(),
            permanent: true,
        })
    }

    #[test]
    fn sync_refresh_applies_plugins() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("good", "").unwrap();
        let plugins = Registry::from_names(&["strip-tracking".into()]).unwrap();
        let fetcher = FnFetcher(sample);
        let new = |r: Report| r.outcome;
        assert_eq!(
            new(refresh_feed(&mut db, &fetcher, &plugins, &Tagger::default(), &feed).unwrap()),
            Outcome::Updated { new: 2 }
        );
        assert_eq!(
            new(refresh_feed(&mut db, &fetcher, &plugins, &Tagger::default(), &feed).unwrap()),
            Outcome::Updated { new: 0 }
        );
        let entries = db.entries_for_feed(feed.id).unwrap();
        assert!(
            entries
                .iter()
                .all(|e| !e.link.as_deref().unwrap().contains("utm_"))
        );
    }

    #[test]
    fn failures_back_off() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("bad", "").unwrap();
        let plugins = Registry::default();
        let now = Utc::now();
        let mut waits = Vec::new();
        for _ in 0..3 {
            let result = fetch(&FnFetcher(sample), &Registry::default(), &feed);
            let report = store(&mut db, &plugins, &Tagger::default(), &feed, result, now)
                .unwrap()
                .unwrap();
            let Outcome::Failed { error, retry_at } = report.outcome else {
                panic!("expected a failure");
            };
            assert_eq!(error, "404");
            waits.push((retry_at - now).num_minutes());
        }
        assert_eq!(waits, vec![5, 10, 20]);
        let f = db.feed(feed.id).unwrap().unwrap();
        assert_eq!((f.failures, f.last_error.as_deref()), (3, Some("404")));
        assert_eq!(backoff(50), TimeDelta::days(1), "capped");
    }

    #[test]
    fn conditional_get_round_trip() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.com/rss", "").unwrap();
        let fetcher = FnFetcher(|r: &Request<'_>| match r.etag {
            Some("\"v1\"") => with_status(r.url, Status::NotModified),
            _ => with_status(
                r.url,
                Status::Ok {
                    body: SAMPLE_RSS.as_bytes().to_vec(),
                    etag: Some("\"v1\"".into()),
                    last_modified: Some("Mon, 02 Nov 2026 10:00:00 GMT".into()),
                },
            ),
        });
        let plugins = Registry::default();
        let first = refresh_feed(&mut db, &fetcher, &plugins, &Tagger::default(), &feed).unwrap();
        assert_eq!(first.outcome, Outcome::Updated { new: 2 });
        let feed = db.feed(feed.id).unwrap().unwrap();
        assert_eq!(feed.etag.as_deref(), Some("\"v1\""));
        let second = refresh_feed(&mut db, &fetcher, &plugins, &Tagger::default(), &feed).unwrap();
        assert_eq!(second.outcome, Outcome::NotModified);
        assert_eq!(second.describe(), "no changes");
    }

    #[test]
    fn gone_throttled_and_moved() {
        let mut db = Db::open_in_memory().unwrap();
        let plugins = Registry::default();
        let now = Utc::now();
        let store_status =
            |db: &mut Db, feed: &Feed, status: Status<Vec<u8>>, url: &str, permanent| {
                let response = Response {
                    status,
                    url: url.to_string(),
                    permanent,
                }
                .try_map(|b, u| feed::parse(&b, u));
                store(db, &plugins, &Tagger::default(), feed, response, now)
                    .unwrap()
                    .unwrap()
            };

        let gone = db.add_feed("https://gone.example/rss", "").unwrap();
        let r = store_status(&mut db, &gone, Status::Gone, &gone.url, true);
        assert_eq!(r.outcome, Outcome::Gone);
        assert!(db.feed(gone.id).unwrap().unwrap().gone);

        let slow = db.add_feed("https://slow.example/rss", "").unwrap();
        let throttled = Status::Throttled {
            retry_after: Some(Duration::from_secs(2 * 3600)),
        };
        let r = store_status(&mut db, &slow, throttled, &slow.url, true);
        let Outcome::Failed { retry_at, .. } = r.outcome else {
            panic!("throttling is a failure");
        };
        assert_eq!(
            (retry_at - now).num_minutes(),
            120,
            "Retry-After beats the 5 min backoff"
        );

        let ok = || Status::Ok {
            body: SAMPLE_RSS.as_bytes().to_vec(),
            etag: Some("v1".to_string()),
            last_modified: None,
        };
        let old = db.add_feed("http://old.example/rss", "").unwrap();
        let r = store_status(&mut db, &old, ok(), "https://new.example/rss", true);
        assert_eq!(r.moved_to.as_deref(), Some("https://new.example/rss"));
        assert!(r.describe().ends_with("moved to https://new.example/rss"));
        let moved = db.feed(old.id).unwrap().unwrap();
        assert_eq!(moved.url, "https://new.example/rss");
        assert_eq!(
            moved.etag.as_deref(),
            Some("v1"),
            "the new URL's validators"
        );

        // A URL only written differently by the server isn't a move.
        let bare = db.add_feed("https://bare.example", "").unwrap();
        let r = store_status(&mut db, &bare, ok(), "https://bare.example/", true);
        assert_eq!(r.moved_to, None);
        assert_eq!(db.feed(bare.id).unwrap().unwrap().url, bare.url);

        let temp = db.add_feed("http://temp.example/rss", "").unwrap();
        let r = store_status(&mut db, &temp, ok(), "https://elsewhere.example/rss", false);
        assert_eq!(r.moved_to, None, "temporary redirects don't move the feed");
        assert_eq!(db.feed(temp.id).unwrap().unwrap().url, temp.url);
    }

    #[test]
    fn store_suggests_tags_from_categories_and_rules() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.com/rss", "").unwrap();
        let rss = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>1</guid><title>Rust 2.0</title><category>Programming</category></item>\
            <item><guid>2</guid><title>Other</title></item></channel></rss>";
        let config = crate::config::Tags {
            categories: true,
            keywords: false,
            max_keywords: 0,
            learned: false,
            max_learned: 0,
            rules: vec![crate::config::TagRule {
                fields: vec!["title".into()],
                accept: true,
                ..crate::config::TagRule::new("rust", "(?i)rust")
            }],
            ..Default::default()
        };
        let tagger = Tagger::new(&config).unwrap();
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, rss.as_bytes().to_vec())));
        refresh_feed(&mut db, &fetcher, &Registry::default(), &tagger, &feed).unwrap();
        let first = db
            .entries_for_feed(feed.id)
            .unwrap()
            .into_iter()
            .find(|e| e.guid == "1")
            .unwrap();
        assert_eq!(first.tags, vec!["Programming", "rust"], "both applied");
        assert!(first.suggested.is_empty());
        let states: Vec<_> = db
            .entry_tags(first.id)
            .unwrap()
            .into_iter()
            .map(|t| (t.tag, t.state))
            .collect();
        assert_eq!(
            states,
            vec![
                ("Programming".to_string(), crate::model::TagState::Auto),
                ("rust".to_string(), crate::model::TagState::Accepted),
            ],
            "only the accept rule's tag counts as the user's"
        );
    }

    /// RSS with `n` filler items plus two about tokio (sharing the word).
    fn corpus_rss(n: usize) -> String {
        let mut items = String::new();
        for i in 0..n {
            items.push_str(&format!(
                "<item><guid>f{i}</guid><title>Filler {i}</title>\
                 <description>Gardening notes number {i}: soil, water, sun.</description></item>"
            ));
        }
        for g in ["t1", "t2"] {
            items.push_str(&format!(
                "<item><guid>{g}</guid><title>Tokio tips</title>\
                 <description>Tokio runtime and tokio tasks. Example {g}.</description></item>"
            ));
        }
        format!("<rss version=\"2.0\"><channel><title>Weekly Rust</title>{items}</channel></rss>")
    }

    #[test]
    fn keywords_are_suggested_once_there_is_a_corpus() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.com/rss", "").unwrap();
        let rss = corpus_rss(25);
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, rss.as_bytes().to_vec())));
        refresh_feed(
            &mut db,
            &fetcher,
            &Registry::default(),
            &Tagger::default(),
            &feed,
        )
        .unwrap();
        assert_eq!(db.keyword_docs().unwrap(), 27);
        let entries = db.entries_for_feed(feed.id).unwrap();
        let tokio = entries.iter().find(|e| e.guid == "t1").unwrap();
        assert_eq!(
            tokio.suggested,
            vec!["tokio"],
            "shared by two entries, frequent in each"
        );
        let filler = entries.iter().find(|e| e.guid == "f3").unwrap();
        assert!(
            !filler.suggested.contains(&"gardening".to_string()),
            "in every filler entry: too common"
        );
        assert_eq!(
            db.entry_tags(tokio.id).unwrap()[0].source,
            crate::model::TagSource::Keyword
        );

        // Too few entries: no keywords yet.
        let mut small = Db::open_in_memory().unwrap();
        let feed = small.add_feed("https://example.com/rss", "").unwrap();
        let rss = corpus_rss(3);
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, rss.as_bytes().to_vec())));
        refresh_feed(
            &mut small,
            &fetcher,
            &Registry::default(),
            &Tagger::default(),
            &feed,
        )
        .unwrap();
        assert!(
            small
                .entries_for_feed(feed.id)
                .unwrap()
                .iter()
                .all(|e| e.suggested.is_empty())
        );
    }

    #[test]
    fn learned_tags_are_applied_to_similar_entries() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.com/rss", "").unwrap();
        // A corpus of filler plus three entries the user tags "async".
        let mut items = String::new();
        for i in 0..25 {
            items.push_str(&format!(
                "<item><guid>f{i}</guid><title>Garden {i}</title><description>Soil water sun \
                 seeds compost {i}.</description></item>"
            ));
        }
        for g in ["a1", "a2", "a3"] {
            items.push_str(&format!(
                "<item><guid>{g}</guid><title>Futures</title><description>Executor future \
                 waker poll executor future pinning {g}.</description></item>"
            ));
        }
        let rss = format!("<rss version=\"2.0\"><channel><title>t</title>{items}</channel></rss>");
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, rss.as_bytes().to_vec())));
        let tagger = Tagger::default();
        refresh_feed(&mut db, &fetcher, &Registry::default(), &tagger, &feed).unwrap();
        for e in db.entries_for_feed(feed.id).unwrap() {
            if e.guid.starts_with('a') {
                db.set_entry_tag(
                    e.id,
                    "async",
                    crate::model::TagState::Accepted,
                    crate::model::TagSource::User,
                )
                .unwrap();
            }
        }

        // A new entry about the same things gets "async" suggested.
        let new = "<rss version=\"2.0\"><channel><title>t</title><item><guid>n</guid>\
            <title>Pinning</title><description>Poll the future; the waker wakes the executor. \
            Future, executor, waker.</description></item><item><guid>g</guid>\
            <title>Garden again</title><description>More soil and water and seeds and \
            compost.</description></item></channel></rss>";
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, new.as_bytes().to_vec())));
        refresh_feed(&mut db, &fetcher, &Registry::default(), &tagger, &feed).unwrap();
        let entries = db.entries_for_feed(feed.id).unwrap();
        let get = |g: &str| entries.iter().find(|e| e.guid == g).unwrap();
        assert!(
            get("n").tags.contains(&"async".to_string()),
            "applied: {:?}",
            get("n")
        );
        assert!(!get("g").tags.contains(&"async".to_string()));
        let source = db
            .entry_tags(get("n").id)
            .unwrap()
            .into_iter()
            .find(|t| t.tag == "async")
            .unwrap()
            .source;
        assert_eq!(source, crate::model::TagSource::Learned);
    }

    #[test]
    fn model_is_cached_until_tags_change() {
        let db = Db::open_in_memory().unwrap();
        let tagger = Tagger::default();
        let first = tagger.model(&db).unwrap();
        assert!(Arc::ptr_eq(&first, &tagger.model(&db).unwrap()), "cached");
        let f = db.add_feed("u", "").unwrap();
        db.set_feed_tags(f.id, &["x".into()]).unwrap();
        let second = tagger.model(&db).unwrap();
        assert!(!Arc::ptr_eq(&first, &second), "rebuilt after a tag change");

        // New entries (examples, through their feed's tags) rebuild it once
        // enough have arrived.
        let mut db = db;
        let entries = |range: std::ops::Range<i64>| -> Vec<NewEntry> {
            range
                .map(|i| NewEntry {
                    guid: format!("g{i}"),
                    title: format!("entry {i}"),
                    ..NewEntry::default()
                })
                .collect()
        };
        db.insert_entries(f.id, &entries(0..MODEL_STALE_AFTER - 1))
            .unwrap();
        assert!(Arc::ptr_eq(&second, &tagger.model(&db).unwrap()), "not yet");
        db.insert_entries(f.id, &entries(100..102)).unwrap();
        assert!(!Arc::ptr_eq(&second, &tagger.model(&db).unwrap()));
    }

    #[test]
    fn retag_backfills_keywords() {
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.com/rss", "").unwrap();
        // Store entries with keywords off, then retag with them on.
        let off = Tagger::new(&crate::config::Tags {
            keywords: false,
            learned: false,
            ..Default::default()
        })
        .unwrap();
        let rss = corpus_rss(25);
        let fetcher =
            FnFetcher(move |r: &Request<'_>| Ok(Response::ok(r.url, rss.as_bytes().to_vec())));
        refresh_feed(&mut db, &fetcher, &Registry::default(), &off, &feed).unwrap();
        assert!(
            db.entries_for_feed(feed.id)
                .unwrap()
                .iter()
                .all(|e| e.suggested.is_empty()),
            "no keywords yet"
        );

        let on = Tagger::default();
        let (df, docs) = db.term_index().unwrap();
        assert_eq!((docs, df.get("tokio").copied()), (27, Some(2)));
        let model = crate::learn::Model::default();
        let known = on.known(&db.tags_in_use().unwrap());
        db.retag(|s, boilerplate| on.retag_suggestions(s, &df, docs, &model, &known, boilerplate))
            .unwrap();
        let t2 = db
            .entries_for_feed(feed.id)
            .unwrap()
            .into_iter()
            .find(|e| e.guid == "t2")
            .unwrap();
        assert_eq!(t2.suggested, vec!["tokio"]);
        assert_eq!(db.keyword_docs().unwrap(), 27);
    }

    #[test]
    fn page_metadata_flow() {
        let page = r#"<meta property="article:tag" content="Tokio"><meta property="article:tag" content="Async">"#;
        let items = Arc::new(Mutex::new(String::new()));
        let fetcher = {
            let items = Arc::clone(&items);
            Arc::new(FnFetcher(move |r: &Request<'_>| {
                let body = match r.page_of {
                    Some(_) => page.to_string(),
                    None => format!(
                        "<rss version=\"2.0\"><channel><title>t</title>{}</channel></rss>",
                        items.lock().unwrap()
                    ),
                };
                Ok(Response::ok(r.url, body.into_bytes()))
            }))
        };
        let item =
            |g: &str, link: &str| format!("<item><guid>{g}</guid><title>{g}</title>{link}</item>");
        let plugins = Arc::new(Registry::from_names(&["page-metadata".into()]).unwrap());
        assert!(plugins.wants_pages());
        let mut db = Db::open_in_memory().unwrap();
        let feed = db.add_feed("https://example.org/rss", "").unwrap();
        let refresh = |db: &mut Db, plugins: &Registry| {
            let feed = db.feed(feed.id).unwrap().unwrap();
            refresh_feed(db, &*fetcher, plugins, &Tagger::default(), &feed).unwrap()
        };

        // The first fetch is the feed's backlog: no pages for it.
        *items.lock().unwrap() = item("old", "<link>https://example.com/old</link>");
        assert!(
            refresh(&mut db, &plugins).pages.is_empty(),
            "no pages on the first fetch"
        );

        // Later, only new entries with http(s) links; private addresses only
        // for pages on the feed's own host.
        items
            .lock()
            .unwrap()
            .push_str(&item("a", "<link>https://example.com/a</link>"));
        items
            .lock()
            .unwrap()
            .push_str(&item("b", "<link>file:///etc/passwd</link>"));
        items.lock().unwrap().push_str(&item("c", ""));
        items
            .lock()
            .unwrap()
            .push_str(&item("d", "<link>https://example.org/d</link>"));
        let r = refresh(&mut db, &plugins);
        let pages: Vec<_> = r
            .pages
            .iter()
            .map(|p| (p.url.as_str(), p.feed_url.as_str()))
            .collect();
        assert_eq!(
            pages,
            vec![
                ("https://example.com/a", "https://example.org/rss"),
                ("https://example.org/d", "https://example.org/rss")
            ]
        );
        assert!(
            refresh(&mut db, &Registry::default()).pages.is_empty(),
            "off without the plugin"
        );

        // At most MAX_PAGES per refresh.
        for i in 0..30 {
            items.lock().unwrap().push_str(&item(
                &format!("n{i}"),
                &format!("<link>https://example.com/{i}</link>"),
            ));
        }
        assert_eq!(refresh(&mut db, &plugins).pages.len(), MAX_PAGES);

        // Fetch a page through the pool; plugins read it on the worker.
        let refresher = Refresher::new(fetcher, Arc::clone(&plugins), 1, 1);
        refresher.spawn_page(r.pages[0].clone());
        let Some(Done::Page { job, result }) = refresher.recv() else {
            panic!("expected a page");
        };
        assert_eq!(
            store_page(&db, &Tagger::default(), &job, result).unwrap(),
            2
        );
        let e = db.entry(job.entry_id).unwrap().unwrap();
        assert_eq!(e.tags, vec!["Async", "Tokio"]);
        assert_eq!(
            db.entry_tags(e.id).unwrap()[0].source,
            crate::model::TagSource::Page
        );
        // A failed or stale page is skipped quietly.
        assert_eq!(
            store_page(&db, &Tagger::default(), &job, Err(anyhow!("404"))).unwrap(),
            0
        );
        let gone = PageJob {
            entry_id: 9999,
            url: "https://x".into(),
            feed_url: "https://x/rss".into(),
        };
        assert_eq!(
            store_page(&db, &Tagger::default(), &gone, Ok(Vec::new())).unwrap(),
            0
        );
    }

    #[test]
    fn host_throttling_expires() {
        let mut q = Queue::default();
        let now = Instant::now();
        assert_eq!(q.throttled_for("a", now), None);
        q.throttle("a", now, None);
        let second = Duration::from_secs(1);
        assert_eq!(
            q.throttled_for("a", now + HOST_BACKOFF - second),
            Some(second)
        );
        assert_eq!(q.throttled_for("b", now), None, "other hosts unaffected");
        assert_eq!(q.throttled_for("a", now + HOST_BACKOFF), None);
        assert!(q.throttled.is_empty(), "expired hosts are forgotten");

        q.throttle("a", now, Some(Duration::from_secs(5)));
        assert_eq!(
            q.throttled_for("a", now + Duration::from_secs(5)),
            None,
            "Retry-After"
        );
        q.throttle("a", now, Some(Duration::from_secs(365 * 24 * 3600)));
        assert_eq!(q.throttled_for("a", now + MAX_HOST_BACKOFF), None, "capped");
    }

    #[test]
    fn a_throttling_host_gets_no_more_feed_requests() {
        let hits = Arc::new(AtomicUsize::new(0));
        let fetcher = {
            let hits = Arc::clone(&hits);
            FnFetcher(move |r: &Request<'_>| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(Response {
                    status: Status::Throttled {
                        retry_after: Some(Duration::from_secs(600)),
                    },
                    url: r.url.into(),
                    permanent: true,
                })
            })
        };
        let refresher = Refresher::new(Arc::new(fetcher), Arc::default(), 1, 1);
        let mut db = Db::open_in_memory().unwrap();
        for i in 0..3 {
            refresher.spawn(
                db.add_feed(&format!("https://slow.example/{i}"), "")
                    .unwrap(),
            );
        }
        let now = Utc::now();
        for _ in 0..3 {
            let Some(Done::Feed { feed, result }) = refresher.recv() else {
                panic!("expected feeds");
            };
            let report = store(
                &mut db,
                &Registry::default(),
                &Tagger::default(),
                &feed,
                result,
                now,
            )
            .unwrap()
            .unwrap();
            let Outcome::Failed { retry_at, .. } = report.outcome else {
                panic!("throttled: {:?}", report.outcome);
            };
            assert!((retry_at - now).num_minutes() >= 9, "waits for the host");
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "only the first was requested"
        );
    }

    #[test]
    fn a_throttling_host_gets_no_more_pages() {
        let hits = Arc::new(AtomicUsize::new(0));
        let fetcher = {
            let hits = Arc::clone(&hits);
            FnFetcher(move |r: &Request<'_>| {
                hits.fetch_add(1, Ordering::SeqCst);
                let status = if r.url.contains("slow.example") {
                    Status::Throttled { retry_after: None }
                } else {
                    Status::Ok {
                        body: b"<html></html>".to_vec(),
                        etag: None,
                        last_modified: None,
                    }
                };
                Ok(Response {
                    status,
                    url: r.url.into(),
                    permanent: true,
                })
            })
        };
        let refresher = Refresher::new(Arc::new(fetcher), Arc::default(), 1, 1);
        let job = |u: &str| PageJob {
            entry_id: 1,
            url: u.into(),
            feed_url: String::new(),
        };
        for i in 0..5 {
            refresher.spawn_page(job(&format!("https://slow.example/{i}")));
        }
        refresher.spawn_page(job("https://fine.example/x"));
        let mut skipped = 0;
        let mut ok = 0;
        for _ in 0..6 {
            match refresher.recv() {
                Some(Done::Page { result: Ok(_), .. }) => ok += 1,
                Some(Done::Page { result: Err(_), .. }) => skipped += 1,
                _ => panic!("expected pages"),
            }
        }
        assert_eq!((ok, skipped), (1, 5), "every page still reports back");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "one request to the slow host, one elsewhere"
        );
        // Pages queued after the throttled response are skipped too.
        refresher.spawn_page(job("https://slow.example/later"));
        assert!(matches!(
            refresher.recv(),
            Some(Done::Page { result: Err(_), .. })
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn feeds_are_fetched_before_pages() {
        let page = |u: &str| Job {
            host: host(u),
            kind: Kind::Page(PageJob {
                entry_id: 1,
                url: u.into(),
                feed_url: String::new(),
            }),
        };
        let feed = |u: &str| Job {
            host: host(u),
            kind: Kind::Feed(Feed {
                url: u.into(),
                ..Feed::default()
            }),
        };
        let pending: VecDeque<Job> = [
            page("https://a/p"),
            feed("https://b/f"),
            feed("https://c/f"),
            page("https://d/p"),
        ]
        .into();
        let mut busy = HashMap::new();
        assert_eq!(
            next_job(&pending, &busy, 1),
            Some(1),
            "first feed, though a page was queued first"
        );
        busy.insert("b".to_string(), 1);
        assert_eq!(next_job(&pending, &busy, 1), Some(2), "skips a busy host");
        busy.insert("c".to_string(), 1);
        assert_eq!(next_job(&pending, &busy, 1), Some(0), "then pages");
        busy.insert("a".to_string(), 1);
        busy.insert("d".to_string(), 1);
        assert_eq!(next_job(&pending, &busy, 1), None);
        assert_eq!(next_job(&pending, &busy, 2), Some(1), "per-host limit 2");
    }

    #[test]
    fn stale_results_are_dropped() {
        let mut db = Db::open_in_memory().unwrap();
        let plugins = Registry::default();
        let parsed = |url: &str| {
            fetch(
                &FnFetcher(sample),
                &Registry::default(),
                &Feed {
                    url: url.into(),
                    ..Feed::default()
                },
            )
        };

        let deleted = db.add_feed("good", "").unwrap();
        db.delete_feed(deleted.id).unwrap();
        assert_eq!(
            store(
                &mut db,
                &plugins,
                &Tagger::default(),
                &deleted,
                parsed("good"),
                Utc::now()
            )
            .unwrap(),
            None
        );

        let edited = db.add_feed("old-url", "").unwrap();
        db.update_feed(edited.id, "new-url", "").unwrap();
        assert_eq!(
            store(
                &mut db,
                &plugins,
                &Tagger::default(),
                &edited,
                parsed("old-url"),
                Utc::now()
            )
            .unwrap(),
            None
        );
        assert_eq!(db.stats().unwrap().entries, 0);
    }

    #[test]
    fn background_refresh() {
        let r = Refresher::new(Arc::new(FnFetcher(sample)), Arc::default(), 2, 1);
        let db = Db::open_in_memory().unwrap();
        for url in ["good", "bad", "panic"] {
            r.spawn(db.add_feed(url, "").unwrap());
        }
        let mut ok = 0;
        for _ in 0..3 {
            let Some(Done::Feed { result, .. }) = r.recv() else {
                panic!("expected a feed result");
            };
            ok += usize::from(result.is_ok());
        }
        assert_eq!(ok, 1, "a panicking fetch still reports back");
    }

    #[test]
    fn pool_limits_concurrency_per_host() {
        for per_host in [1, 2] {
            let (max_host, max_total) = run_pool(4, per_host);
            assert_eq!(max_host, per_host, "per-host limit {per_host}");
            assert!(max_total <= 4, "never more than the pool size");
            assert!(max_total >= 2, "hosts are fetched in parallel");
        }
    }

    /// Fetch 4 hosts x 4 feeds with a pool of `workers`; returns the most
    /// requests seen at once for one host and overall.
    fn run_pool(workers: usize, per_host: usize) -> (usize, usize) {
        let running: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let max_per_host = Arc::new(AtomicUsize::new(0));
        let max_total = Arc::new(AtomicUsize::new(0));
        let fetcher = {
            let (running, max_per_host, max_total) = (
                Arc::clone(&running),
                Arc::clone(&max_per_host),
                Arc::clone(&max_total),
            );
            FnFetcher(move |r: &Request<'_>| {
                let h = host(r.url);
                {
                    let mut running = running.lock().unwrap();
                    *running.entry(h.clone()).or_default() += 1;
                    max_per_host.fetch_max(running[&h], Ordering::SeqCst);
                    max_total.fetch_max(running.values().sum(), Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(20));
                *running.lock().unwrap().get_mut(&h).unwrap() -= 1;
                Ok(Response::ok(r.url, SAMPLE_RSS.as_bytes().to_vec()))
            })
        };
        let refresher = Refresher::new(Arc::new(fetcher), Arc::default(), workers, per_host);
        let db = Db::open_in_memory().unwrap();
        let mut n = 0;
        for host in ["a.example", "b.example", "c.example", "d.example"] {
            for i in 0..4 {
                refresher.spawn(db.add_feed(&format!("https://{host}/{i}"), "").unwrap());
                n += 1;
            }
        }
        for _ in 0..n {
            assert!(matches!(
                refresher.recv(),
                Some(Done::Feed { result: Ok(_), .. })
            ));
        }
        (
            max_per_host.load(Ordering::SeqCst),
            max_total.load(Ordering::SeqCst),
        )
    }
}
