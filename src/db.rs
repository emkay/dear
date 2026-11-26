//! SQLite persistence.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::model::{Entry, Feed, FeedSummary, NewEntry, Stats};

const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE feeds (
    id           INTEGER PRIMARY KEY,
    url          TEXT NOT NULL UNIQUE,
    title        TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    last_fetched TEXT,
    last_error   TEXT
);
CREATE TABLE entries (
    id         INTEGER PRIMARY KEY,
    feed_id    INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    guid       TEXT NOT NULL,
    title      TEXT NOT NULL,
    link       TEXT,
    author     TEXT,
    published  TEXT,
    content    TEXT NOT NULL,
    read       INTEGER NOT NULL DEFAULT 0,
    fetched_at TEXT NOT NULL,
    UNIQUE (feed_id, guid)
);
CREATE INDEX entries_unread ON entries(read, published);
CREATE TABLE counters (
    name  TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
"#,
    // 2: starred entries
    r#"
ALTER TABLE entries ADD COLUMN starred INTEGER NOT NULL DEFAULT 0;
CREATE INDEX entries_starred ON entries(starred) WHERE starred = 1;
"#,
    // 3: folders
    r#"
ALTER TABLE feeds ADD COLUMN folder TEXT;
"#,
    // 4: collapsed folders in the feed list
    r#"
CREATE TABLE collapsed_folders (name TEXT PRIMARY KEY);
"#,
    // 5: superseded by 6 (tracked when entries were last listed by their feed)
    r#"
ALTER TABLE entries ADD COLUMN last_seen TEXT;
"#,
    // 6: remember deleted entries so a refresh never re-adds them as unread
    r#"
CREATE TABLE deleted_entries (
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    guid    TEXT NOT NULL,
    PRIMARY KEY (feed_id, guid)
) WITHOUT ROWID;
ALTER TABLE entries DROP COLUMN last_seen;
"#,
    // 7: archiving; the dashboard becomes an inbox of non-archived entries.
    // Entries already read were hidden from the dashboard, so archive them.
    r#"
ALTER TABLE entries ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
UPDATE entries SET archived = 1 WHERE read = 1;
CREATE INDEX entries_inbox ON entries(archived, published);
"#,
    // 8: polite fetching: conditional GET, backoff, feeds that are gone
    r#"
ALTER TABLE feeds ADD COLUMN etag TEXT;
ALTER TABLE feeds ADD COLUMN last_modified TEXT;
ALTER TABLE feeds ADD COLUMN failures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE feeds ADD COLUMN next_fetch_after TEXT;
ALTER TABLE feeds ADD COLUMN gone INTEGER NOT NULL DEFAULT 0;
"#,
];

/// Switch to WAL journaling. The switch needs an exclusive lock and SQLite
/// reports "busy" right away instead of waiting, so retry for a few seconds
/// while another dear process is opening the same database.
fn enable_wal(conn: &Connection) -> rusqlite::Result<()> {
    let mut attempts = 0;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

pub struct Db {
    conn: Connection,
}

/// Feeds without a title use their URL, which `record_success` later replaces
/// with the feed's own title.
fn title_or_url<'a>(title: &'a str, url: &'a str) -> &'a str {
    match title.trim() {
        "" => url,
        t => t,
    }
}

/// Normalise a folder name: blank means "no folder".
fn folder_name(folder: Option<&str>) -> Option<&str> {
    folder.map(str::trim).filter(|f| !f.is_empty())
}

/// Unfiled feeds first, then by folder, then by title.
/// The case-sensitive `f.folder` tiebreak keeps folders whose names differ
/// only in case ("Tech", "tech") contiguous, as `feed_rows` and OPML export
/// expect.
const FEED_ORDER: &str = "ORDER BY f.folder IS NOT NULL, f.folder COLLATE NOCASE, f.folder, \
     f.title COLLATE NOCASE";

fn ts(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339()
}

fn parse_ts(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn feed_from_row(r: &Row<'_>) -> rusqlite::Result<Feed> {
    Ok(Feed {
        id: r.get("id")?,
        url: r.get("url")?,
        title: r.get("title")?,
        folder: r.get("folder")?,
        last_fetched: parse_ts(r.get("last_fetched")?),
        last_error: r.get("last_error")?,
        etag: r.get("etag")?,
        last_modified: r.get("last_modified")?,
        failures: r.get("failures")?,
        next_fetch_after: parse_ts(r.get("next_fetch_after")?),
        gone: r.get("gone")?,
    })
}

fn entry_from_row(r: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get("id")?,
        feed_id: r.get("feed_id")?,
        feed_title: r.get("feed_title")?,
        guid: r.get("guid")?,
        title: r.get("title")?,
        link: r.get("link")?,
        author: r.get("author")?,
        published: parse_ts(r.get("published")?),
        content: r.get("content")?,
        read: r.get("read")?,
        starred: r.get("starred")?,
        archived: r.get("archived")?,
    })
}

const ENTRY_SELECT: &str = "SELECT e.id, e.feed_id, f.title AS feed_title, e.guid, e.title, \
     e.link, e.author, e.published, e.content, e.read, e.starred, e.archived \
     FROM entries e JOIN feeds f ON f.id = e.feed_id";

const LIFETIME_READ: &str = "lifetime_read";

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)?;
        enable_wal(&conn).context("enabling WAL")?;
        let mut db = Self { conn };
        db.migrate().context("migrating the database")?;
        Ok(db)
    }

    /// Start a write transaction that takes the write lock up front, so two
    /// dear processes on one database queue up instead of failing mid-way.
    fn write_tx(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }

    fn migrate(&mut self) -> Result<()> {
        // Read the version under the write lock: another process may be
        // migrating the same file right now.
        let tx = self.write_tx()?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let version = usize::try_from(version).unwrap_or(usize::MAX);
        if version > MIGRATIONS.len() {
            bail!("database schema version {version} is newer than this build supports");
        }
        for sql in &MIGRATIONS[version..] {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", MIGRATIONS.len() as i64)?;
        tx.commit()?;
        Ok(())
    }

    // ---- feeds -----------------------------------------------------------

    pub fn add_feed(&self, url: &str, title: &str) -> Result<Feed> {
        let url = url.trim();
        if url.is_empty() {
            bail!("feed URL cannot be empty");
        }
        let title = if title.trim().is_empty() {
            url
        } else {
            title.trim()
        };
        self.conn
            .execute(
                "INSERT INTO feeds (url, title, created_at) VALUES (?1, ?2, ?3)",
                params![url, title_or_url(title, url), ts(&Utc::now())],
            )
            .with_context(|| format!("adding feed {url}"))?;
        let id = self.conn.last_insert_rowid();
        self.feed(id)?.context("feed vanished after insert")
    }

    pub fn update_feed(&self, id: i64, url: &str, title: &str) -> Result<()> {
        let url = url.trim();
        if url.is_empty() {
            bail!("feed URL cannot be empty");
        }
        let n = self.conn.execute(
            "UPDATE feeds SET url = ?2, title = ?3 WHERE id = ?1",
            params![id, url, title_or_url(title, url)],
        )?;
        if n == 0 {
            bail!("no feed with id {id}");
        }
        Ok(())
    }

    pub fn delete_feed(&self, id: i64) -> Result<()> {
        let n = self.conn.execute("DELETE FROM feeds WHERE id = ?1", [id])?;
        if n == 0 {
            bail!("no feed with id {id}");
        }
        Ok(())
    }

    pub fn feed(&self, id: i64) -> Result<Option<Feed>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM feeds WHERE id = ?1", [id], feed_from_row)
            .optional()?)
    }

    pub fn feeds(&self) -> Result<Vec<Feed>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT * FROM feeds f {FEED_ORDER}"))?;
        let rows = stmt.query_map([], feed_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn feed_summaries(&self) -> Result<Vec<FeedSummary>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT f.*, \
               COALESCE(SUM(CASE WHEN e.read = 0 THEN 1 ELSE 0 END), 0) AS unread, \
               COUNT(e.id) AS total \
             FROM feeds f LEFT JOIN entries e ON e.feed_id = f.id \
             GROUP BY f.id {FEED_ORDER}"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(FeedSummary {
                feed: feed_from_row(r)?,
                unread: r.get("unread")?,
                total: r.get("total")?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_folder(&self, feed_id: i64, folder: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE feeds SET folder = ?2 WHERE id = ?1",
            params![feed_id, folder_name(folder)],
        )?;
        Ok(())
    }

    /// Move every feed in folder `old` to `new` (`None` or blank: no folder).
    /// Renaming onto an existing folder merges the two. A collapsed folder
    /// stays collapsed under its new name.
    pub fn rename_folder(&self, old: &str, new: Option<&str>) -> Result<usize> {
        let new = folder_name(new);
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE feeds SET folder = ?2 WHERE folder = ?1",
            params![old, new],
        )?;
        let was_collapsed = tx.execute("DELETE FROM collapsed_folders WHERE name = ?1", [old])? > 0;
        if let (true, Some(new)) = (was_collapsed, new) {
            tx.execute(
                "INSERT OR IGNORE INTO collapsed_folders (name) VALUES (?1)",
                [new],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Names of collapsed folders that still contain feeds.
    pub fn collapsed_folders(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM collapsed_folders \
             WHERE name IN (SELECT folder FROM feeds WHERE folder IS NOT NULL)",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_collapsed(&self, folder: &str, collapsed: bool) -> Result<()> {
        let sql = if collapsed {
            "INSERT OR IGNORE INTO collapsed_folders (name) VALUES (?1)"
        } else {
            "DELETE FROM collapsed_folders WHERE name = ?1"
        };
        self.conn.execute(sql, [folder])?;
        Ok(())
    }

    /// Record a successful fetch (including 304 Not Modified): clears errors
    /// and backoff, stores the validators, and replaces a placeholder title
    /// (the URL) with the feed's own `title`.
    pub fn record_success(
        &self,
        id: i64,
        title: Option<&str>,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE feeds SET last_fetched = ?2, last_error = NULL, failures = 0, \
               next_fetch_after = NULL, gone = 0, etag = ?3, last_modified = ?4, \
               title = CASE WHEN ?5 IS NOT NULL AND title = url THEN ?5 ELSE title END \
             WHERE id = ?1",
            params![id, ts(&Utc::now()), etag, last_modified, title],
        )?;
        Ok(())
    }

    /// A 304: like a success, but the validators and title are unchanged.
    pub fn record_not_modified(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE feeds SET last_fetched = ?2, last_error = NULL, failures = 0, \
               next_fetch_after = NULL, gone = 0 WHERE id = ?1",
            params![id, ts(&Utc::now())],
        )?;
        Ok(())
    }

    /// Record a failed fetch: count it and don't auto-refresh before
    /// `retry_at`.
    pub fn record_failure(&self, id: i64, error: &str, retry_at: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE feeds SET last_fetched = ?2, last_error = ?3, failures = failures + 1, \
               next_fetch_after = ?4 WHERE id = ?1",
            params![id, ts(&Utc::now()), error, ts(&retry_at)],
        )?;
        Ok(())
    }

    /// The server says the feed is gone: stop auto-refreshing it.
    pub fn mark_gone(&self, id: i64, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE feeds SET last_fetched = ?2, last_error = ?3, gone = 1 WHERE id = ?1",
            params![id, ts(&Utc::now()), error],
        )?;
        Ok(())
    }

    /// Point a feed at the URL it permanently moved to. Returns false (and
    /// changes nothing) if another feed already has that URL.
    pub fn move_feed(&self, id: i64, url: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE feeds SET url = ?2, \
               title = CASE WHEN title = url THEN ?2 ELSE title END, \
               etag = NULL, last_modified = NULL \
             WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM feeds WHERE url = ?2)",
            params![id, url],
        )?;
        Ok(n > 0)
    }

    // ---- entries ---------------------------------------------------------

    /// Insert entries not already stored (matched by guid) and return how
    /// many were new. Existing entries, including their read state, are left
    /// untouched, and entries removed by cleanup are not re-added.
    pub fn insert_entries(&mut self, feed_id: i64, entries: &[NewEntry]) -> Result<usize> {
        let tx = self.write_tx()?;
        let mut inserted = 0;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO entries \
                   (feed_id, guid, title, link, author, published, content, fetched_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 \
                 WHERE NOT EXISTS \
                   (SELECT 1 FROM deleted_entries WHERE feed_id = ?1 AND guid = ?2) \
                 ON CONFLICT (feed_id, guid) DO NOTHING",
            )?;
            let now = ts(&Utc::now());
            for e in entries {
                inserted += stmt.execute(params![
                    feed_id,
                    e.guid,
                    e.title,
                    e.link,
                    e.author,
                    e.published.as_ref().map(ts),
                    e.content,
                    now,
                ])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Delete archived, unstarred entries older than `cutoff` (by publish
    /// date, or fetch date if unknown). Entries still on the dashboard are
    /// left alone. Their guids are remembered so that feeds
    /// still listing them don't bring them back as unread.
    pub fn delete_old_read(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        const OLD_READ: &str =
            "archived = 1 AND starred = 0 AND COALESCE(published, fetched_at) < ?1";
        let cutoff = ts(&cutoff);
        let tx = self.write_tx()?;
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO deleted_entries (feed_id, guid) \
                 SELECT feed_id, guid FROM entries WHERE {OLD_READ}"
            ),
            [&cutoff],
        )?;
        let n = tx.execute(&format!("DELETE FROM entries WHERE {OLD_READ}"), [&cutoff])?;
        tx.commit()?;
        Ok(n)
    }

    pub fn entry(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self
            .conn
            .query_row(
                &format!("{ENTRY_SELECT} WHERE e.id = ?1"),
                [id],
                entry_from_row,
            )
            .optional()?)
    }

    pub fn entries_for_feed(&self, feed_id: i64) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE e.feed_id = ?1 ORDER BY e.published DESC, e.id DESC"
        ))?;
        let rows = stmt.query_map([feed_id], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The dashboard: every entry not archived, read or not.
    pub fn inbox_entries(&self) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE e.archived = 0 ORDER BY e.published DESC, e.id DESC"
        ))?;
        let rows = stmt.query_map([], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn unread_entries(&self) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE e.read = 0 ORDER BY e.published DESC, e.id DESC"
        ))?;
        let rows = stmt.query_map([], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn entries_for_folder(&self, folder: &str) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE f.folder = ?1 ORDER BY e.published DESC, e.id DESC"
        ))?;
        let rows = stmt.query_map([folder], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn starred_entries(&self) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE e.starred = 1 ORDER BY e.published DESC, e.id DESC"
        ))?;
        let rows = stmt.query_map([], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_starred(&self, entry_id: i64, starred: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE entries SET starred = ?2 WHERE id = ?1",
            params![entry_id, starred],
        )?;
        Ok(())
    }

    /// Entries from any feed whose title or content contains `query`
    /// (ASCII case-insensitive), newest first, at most 500.
    pub fn search_entries(&self, query: &str) -> Result<Vec<Entry>> {
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let mut stmt = self.conn.prepare(&format!(
            "{ENTRY_SELECT} WHERE e.title LIKE ?1 ESCAPE '\\' OR e.content LIKE ?1 ESCAPE '\\' \
             ORDER BY e.published DESC, e.id DESC LIMIT 500"
        ))?;
        let rows = stmt.query_map([format!("%{escaped}%")], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark an entry read or unread. Marking it unread also un-archives it,
    /// so it is back on the dashboard.
    pub fn set_read(&self, entry_id: i64, read: bool) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE entries SET read = ?2, archived = archived AND ?2 \
             WHERE id = ?1 AND read != ?2",
            params![entry_id, read],
        )?;
        if read && n > 0 {
            self.bump_counter(LIFETIME_READ, 1)?;
        }
        Ok(())
    }

    /// Archive (which also marks read) or un-archive entries.
    pub fn set_archived(&self, entry_ids: &[i64], archived: bool) -> Result<()> {
        let tx = self.write_tx()?;
        for &id in entry_ids {
            if archived {
                self.set_read(id, true)?;
            }
            tx.execute(
                "UPDATE entries SET archived = ?2 WHERE id = ?1",
                params![id, archived],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_feed_read(&self, feed_id: i64) -> Result<usize> {
        let n = self.conn.execute(
            "UPDATE entries SET read = 1 WHERE feed_id = ?1 AND read = 0",
            [feed_id],
        )?;
        self.bump_counter(LIFETIME_READ, n as i64)?;
        Ok(n)
    }

    pub fn mark_folder_read(&self, folder: &str) -> Result<usize> {
        let n = self.conn.execute(
            "UPDATE entries SET read = 1 WHERE read = 0 \
             AND feed_id IN (SELECT id FROM feeds WHERE folder = ?1)",
            [folder],
        )?;
        self.bump_counter(LIFETIME_READ, n as i64)?;
        Ok(n)
    }

    // ---- counters / stats ------------------------------------------------

    fn bump_counter(&self, name: &str, by: i64) -> Result<()> {
        if by == 0 {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO counters (name, value) VALUES (?1, ?2) \
             ON CONFLICT (name) DO UPDATE SET value = value + excluded.value",
            params![name, by],
        )?;
        Ok(())
    }

    fn counter(&self, name: &str) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT value FROM counters WHERE name = ?1", [name], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0))
    }

    pub fn stats(&self) -> Result<Stats> {
        let (feeds, entries, unread, starred, inbox): (i64, i64, i64, i64, i64) =
            self.conn.query_row(
                "SELECT (SELECT COUNT(*) FROM feeds), COUNT(*), \
                        COALESCE(SUM(CASE WHEN read = 0 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(starred), 0), \
                        COALESCE(SUM(CASE WHEN archived = 0 THEN 1 ELSE 0 END), 0) \
                 FROM entries",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        Ok(Stats {
            feeds,
            entries,
            unread,
            read: entries - unread,
            starred,
            inbox,
            lifetime_read: self.counter(LIFETIME_READ)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn entry(guid: &str) -> NewEntry {
        NewEntry {
            guid: guid.into(),
            title: format!("title {guid}"),
            content: "<p>hi</p>".into(),
            ..Default::default()
        }
    }

    #[test]
    fn feed_crud() {
        let db = Db::open_in_memory().unwrap();
        let f = db.add_feed("https://a.example/rss", "").unwrap();
        assert_eq!(f.title, "https://a.example/rss");
        db.update_feed(f.id, "https://b.example/rss", " ").unwrap();
        assert_eq!(
            db.feed(f.id).unwrap().unwrap().title,
            "https://b.example/rss"
        );
        db.update_feed(f.id, "https://b.example/rss", "B").unwrap();
        let f2 = db.feed(f.id).unwrap().unwrap();
        assert_eq!(
            (f2.url.as_str(), f2.title.as_str()),
            ("https://b.example/rss", "B")
        );
        assert!(db.add_feed("https://b.example/rss", "dup").is_err());
        db.delete_feed(f.id).unwrap();
        assert!(db.feeds().unwrap().is_empty());
        assert!(db.delete_feed(f.id).is_err());
    }

    #[test]
    fn rejects_empty_url() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.add_feed("  ", "x").is_err());
    }

    #[test]
    fn upsert_and_counts() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        assert_eq!(
            db.insert_entries(f.id, &[entry("1"), entry("2")]).unwrap(),
            2
        );
        assert_eq!(
            db.insert_entries(f.id, &[entry("2"), entry("3")]).unwrap(),
            1
        );

        let unread = db.unread_entries().unwrap();
        assert_eq!(unread.len(), 3);
        db.set_read(unread[0].id, true).unwrap();
        db.set_read(unread[0].id, true).unwrap(); // idempotent

        // re-fetching a read entry keeps it read
        db.insert_entries(f.id, &[entry(&unread[0].guid)]).unwrap();
        assert!(db.entry(unread[0].id).unwrap().unwrap().read);

        let s = db.stats().unwrap();
        assert_eq!((s.feeds, s.entries, s.unread, s.read), (1, 3, 2, 1));
        assert_eq!(s.lifetime_read, 1);

        let sums = db.feed_summaries().unwrap();
        assert_eq!((sums[0].unread, sums[0].total), (2, 3));

        assert_eq!(db.mark_feed_read(f.id).unwrap(), 2);
        let s = db.stats().unwrap();
        assert_eq!((s.unread, s.lifetime_read), (0, 3));

        // marking unread does not reduce the lifetime counter
        db.set_read(unread[0].id, false).unwrap();
        assert_eq!(db.stats().unwrap().lifetime_read, 3);
    }

    #[test]
    fn search_matches_title_and_content() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let mut a = entry("a");
        a.title = "Rust 2026".into();
        let mut b = entry("b");
        b.content = "<p>about 100% of cases_x</p>".into();
        db.insert_entries(f.id, &[a, b, entry("c")]).unwrap();
        let titles = |q: &str| -> Vec<String> {
            db.search_entries(q)
                .unwrap()
                .into_iter()
                .map(|e| e.guid)
                .collect()
        };
        assert_eq!(titles("rust"), vec!["a"], "case-insensitive title");
        assert_eq!(titles("100%"), vec!["b"], "content, % is literal");
        assert_eq!(titles("s_x"), vec!["b"], "_ is literal");
        assert!(titles("0_%").is_empty());
        // read entries are included
        let a_id = db.search_entries("rust").unwrap()[0].id;
        db.set_read(a_id, true).unwrap();
        assert_eq!(titles("rust"), vec!["a"]);
    }

    #[test]
    fn starring() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(f.id, &[entry("1"), entry("2")]).unwrap();
        let id = db.unread_entries().unwrap()[0].id;
        db.set_starred(id, true).unwrap();
        let starred = db.starred_entries().unwrap();
        assert_eq!(starred.len(), 1);
        assert!(starred[0].starred);
        assert_eq!(db.stats().unwrap().starred, 1);
        // starring is independent of read state
        db.mark_feed_read(f.id).unwrap();
        assert_eq!(db.starred_entries().unwrap().len(), 1);
        db.set_starred(id, false).unwrap();
        assert!(db.starred_entries().unwrap().is_empty());
    }

    #[test]
    fn migrates_v1_database() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO feeds (url, title, created_at) VALUES ('u', 't', '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries (feed_id, guid, title, content, fetched_at) \
             VALUES (1, 'g', 'old', '', '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries (feed_id, guid, title, content, fetched_at, read) \
             VALUES (1, 'r', 'was read', '', '', 1)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let inbox = db.inbox_entries().unwrap();
        assert_eq!(
            inbox.len(),
            1,
            "entries read before archiving existed are archived"
        );
        let e = &db.unread_entries().unwrap()[0];
        assert_eq!((e.title.as_str(), e.starred), ("old", false));
        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
    }

    #[test]
    fn folders() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        let c = db.add_feed("c", "C").unwrap();
        db.set_folder(a.id, Some(" Tech ")).unwrap();
        db.set_folder(b.id, Some("News")).unwrap();
        db.set_folder(c.id, Some("  ")).unwrap();
        let order: Vec<_> = db
            .feeds()
            .unwrap()
            .into_iter()
            .map(|f| (f.title, f.folder))
            .collect();
        assert_eq!(
            order,
            vec![
                ("C".into(), None),
                ("B".into(), Some("News".into())),
                ("A".into(), Some("Tech".into())),
            ],
            "unfiled first, then by folder; names trimmed, blank is none"
        );

        db.insert_entries(a.id, &[entry("1"), entry("2")]).unwrap();
        db.insert_entries(b.id, &[entry("3")]).unwrap();
        assert_eq!(db.entries_for_folder("Tech").unwrap().len(), 2);
        assert_eq!(db.mark_folder_read("Tech").unwrap(), 2);
        let s = db.stats().unwrap();
        assert_eq!((s.unread, s.lifetime_read), (1, 2));

        assert_eq!(db.rename_folder("Tech", Some("News")).unwrap(), 1);
        assert_eq!(db.entries_for_folder("News").unwrap().len(), 3, "merged");
        db.rename_folder("News", Some("")).unwrap();
        assert!(db.feeds().unwrap().iter().all(|f| f.folder.is_none()));
    }

    #[test]
    fn collapsed_folders() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        db.set_folder(a.id, Some("Tech")).unwrap();
        db.set_collapsed("Tech", true).unwrap();
        db.set_collapsed("Tech", true).unwrap();
        db.set_collapsed("Gone", true).unwrap();
        let names = |db: &Db| {
            let mut v: Vec<_> = db.collapsed_folders().unwrap().into_iter().collect();
            v.sort();
            v
        };
        assert_eq!(
            names(&db),
            vec!["Tech"],
            "folders without feeds are ignored"
        );

        db.rename_folder("Tech", Some("Rust")).unwrap();
        assert_eq!(names(&db), vec!["Rust"], "rename keeps it collapsed");
        db.rename_folder("Rust", None).unwrap();
        assert!(names(&db).is_empty());

        db.set_folder(a.id, Some("Tech")).unwrap();
        db.set_collapsed("Tech", true).unwrap();
        db.set_collapsed("Tech", false).unwrap();
        assert!(names(&db).is_empty());
    }

    #[test]
    fn cleanup_deletes_old_read_entries_for_good() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let now = Utc::now();
        let old = |guid: &str| NewEntry {
            published: Some(now - TimeDelta::days(100)),
            ..entry(guid)
        };
        let all = [old("read"), old("unread"), old("starred"), entry("recent")];
        db.insert_entries(f.id, &all).unwrap();
        for e in db.unread_entries().unwrap() {
            if e.guid != "unread" {
                db.set_archived(&[e.id], true).unwrap();
            }
            if e.guid == "starred" {
                db.set_starred(e.id, true).unwrap();
            }
        }
        // Read but still on the dashboard: kept.
        let inbox = db.add_feed("u2", "t2").unwrap();
        db.insert_entries(inbox.id, &[old("in-inbox")]).unwrap();
        let in_inbox = db.entries_for_feed(inbox.id).unwrap()[0].id;
        db.set_read(in_inbox, true).unwrap();

        let cutoff = now - TimeDelta::days(30);
        assert_eq!(db.delete_old_read(cutoff).unwrap(), 1);
        assert!(db.entry(in_inbox).unwrap().is_some());
        assert_eq!(db.delete_old_read(cutoff).unwrap(), 0);
        let guids = |db: &Db| {
            let mut v: Vec<_> = db
                .entries_for_feed(f.id)
                .unwrap()
                .into_iter()
                .map(|e| e.guid)
                .collect();
            v.sort();
            v
        };
        assert_eq!(guids(&db), vec!["recent", "starred", "unread"]);
        assert_eq!(
            db.stats().unwrap().lifetime_read,
            4,
            "lifetime count survives"
        );

        // The feed still lists the deleted entry: it must not come back.
        assert_eq!(db.insert_entries(f.id, &all).unwrap(), 0);
        assert_eq!(guids(&db), vec!["recent", "starred", "unread"]);

        // Deleting the feed forgets its deleted entries too.
        db.delete_feed(f.id).unwrap();
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM deleted_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn folders_differing_in_case_stay_grouped() {
        let db = Db::open_in_memory().unwrap();
        for (url, title, folder) in [("1", "a", "Tech"), ("2", "b", "tech"), ("3", "c", "Tech")] {
            let f = db.add_feed(url, title).unwrap();
            db.set_folder(f.id, Some(folder)).unwrap();
        }
        let folders: Vec<_> = db
            .feeds()
            .unwrap()
            .into_iter()
            .filter_map(|f| f.folder)
            .collect();
        assert_eq!(folders, vec!["Tech", "Tech", "tech"]);
    }

    #[test]
    fn archiving() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(f.id, &[entry("1"), entry("2"), entry("3")])
            .unwrap();
        let ids: Vec<_> = db.unread_entries().unwrap().iter().map(|e| e.id).collect();

        db.set_read(ids[0], true).unwrap();
        assert_eq!(
            db.inbox_entries().unwrap().len(),
            3,
            "read entries stay in the inbox"
        );

        db.set_archived(&ids[..2], true).unwrap();
        let inbox = db.inbox_entries().unwrap();
        assert_eq!(inbox.iter().map(|e| e.id).collect::<Vec<_>>(), vec![ids[2]]);
        let archived = db.entry(ids[1]).unwrap().unwrap();
        assert!(archived.archived && archived.read, "archiving marks read");
        assert_eq!(db.stats().unwrap().lifetime_read, 2, "counted once each");

        db.set_read(ids[1], false).unwrap();
        let back = db.entry(ids[1]).unwrap().unwrap();
        assert!(
            !back.read && !back.archived,
            "unread means back in the inbox"
        );

        db.set_archived(&[ids[0]], false).unwrap();
        let e = db.entry(ids[0]).unwrap().unwrap();
        assert!(e.read && !e.archived, "un-archiving keeps it read");
        assert_eq!(db.inbox_entries().unwrap().len(), 3);
    }

    #[test]
    fn concurrent_first_open_migrates_once() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dear.db");
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let path = path.clone();
                    std::thread::spawn(move || Db::open(&path).map(|_| ()))
                })
                .collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn delete_cascades() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(f.id, &[entry("1")]).unwrap();
        db.delete_feed(f.id).unwrap();
        assert_eq!(db.stats().unwrap().entries, 0);
    }

    #[test]
    fn fetch_bookkeeping() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("u1", "").unwrap();
        let b = db.add_feed("u2", "Mine").unwrap();
        db.record_success(a.id, Some("Real"), Some("\"v1\""), Some("lm"))
            .unwrap();
        db.record_success(b.id, Some("Real"), None, None).unwrap();
        let a = db.feed(a.id).unwrap().unwrap();
        assert_eq!(a.title, "Real", "placeholder title replaced");
        assert_eq!(
            (a.etag.as_deref(), a.last_modified.as_deref()),
            (Some("\"v1\""), Some("lm"))
        );
        assert_eq!(
            db.feed(b.id).unwrap().unwrap().title,
            "Mine",
            "user title kept"
        );

        let later = Utc::now() + TimeDelta::minutes(10);
        db.record_failure(a.id, "boom", later).unwrap();
        db.record_failure(a.id, "boom again", later).unwrap();
        let f = db.feed(a.id).unwrap().unwrap();
        assert_eq!(
            (f.failures, f.last_error.as_deref()),
            (2, Some("boom again"))
        );
        assert!(f.next_fetch_after.is_some());
        assert_eq!(
            f.etag.as_deref(),
            Some("\"v1\""),
            "validators survive failures"
        );

        db.record_not_modified(a.id).unwrap();
        let f = db.feed(a.id).unwrap().unwrap();
        assert_eq!(
            (f.failures, f.last_error, f.next_fetch_after),
            (0, None, None)
        );

        db.mark_gone(a.id, "gone").unwrap();
        assert!(db.feed(a.id).unwrap().unwrap().gone);
        db.record_success(a.id, None, None, None).unwrap();
        assert!(
            !db.feed(a.id).unwrap().unwrap().gone,
            "a success revives it"
        );
    }

    #[test]
    fn moving_a_feed() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("http://old/rss", "").unwrap();
        let b = db.add_feed("http://taken/rss", "B").unwrap();
        db.record_success(a.id, None, Some("e"), None).unwrap();
        assert!(db.move_feed(a.id, "https://new/rss").unwrap());
        let a = db.feed(a.id).unwrap().unwrap();
        assert_eq!(a.url, "https://new/rss");
        assert_eq!(
            a.title, "https://new/rss",
            "placeholder title follows the URL"
        );
        assert_eq!(a.etag, None, "validators belong to the old URL");
        assert!(
            !db.move_feed(a.id, &b.url).unwrap(),
            "URL already subscribed"
        );
        assert_eq!(db.feed(a.id).unwrap().unwrap().url, "https://new/rss");
    }

    #[test]
    fn reopen_file_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/dear.db");
        Db::open(&path).unwrap().add_feed("u", "t").unwrap();
        assert_eq!(Db::open(&path).unwrap().feeds().unwrap().len(), 1);
    }
}
