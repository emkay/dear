//! SQLite persistence.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::html::plain_text;
use crate::model::{
    AutoStats, Entry, EntryTag, Feed, FeedSummary, NewEntry, Stats, Suggestion, TAG_KEY_VERSION,
    TagInfo, TagSource, TagState, TagSummary, ends_in_acronym, tag_key, tag_name,
};
use crate::tagging::Subject;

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
    // 9: tags replace folders. A feed can have several tags; each folder
    // becomes a tag (folders differing only in case merge), keeping its
    // collapsed state.
    r#"
CREATE TABLE tags (
    id        INTEGER PRIMARY KEY,
    name      TEXT NOT NULL UNIQUE COLLATE NOCASE,
    collapsed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE feed_tags (
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    tag_id  INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (feed_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX feed_tags_tag ON feed_tags(tag_id);
INSERT OR IGNORE INTO tags (name)
    SELECT folder FROM feeds WHERE folder IS NOT NULL ORDER BY id;
INSERT INTO feed_tags (feed_id, tag_id)
    SELECT f.id, t.id FROM feeds f JOIN tags t ON t.name = f.folder;
UPDATE tags SET collapsed = 1 WHERE name IN (SELECT name FROM collapsed_folders);
DROP TABLE collapsed_folders;
ALTER TABLE feeds DROP COLUMN folder;
"#,
    // 10: tags on entries: suggestions (from feed categories, rules and
    // plugins) and their accepted / rejected state.
    r#"
CREATE TABLE entry_tags (
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    tag_id   INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    state    TEXT NOT NULL,
    source   TEXT NOT NULL,
    PRIMARY KEY (entry_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX entry_tags_tag ON entry_tags(tag_id, state);
"#,
    // 11: document frequency of words, for keyword suggestions
    r#"
CREATE TABLE term_df (
    term TEXT PRIMARY KEY,
    df   INTEGER NOT NULL
) WITHOUT ROWID;
"#,
    // 12: a covering index for the per-reload counts (stats, feed and tag
    // summaries), so they read the index instead of whole rows with their
    // content.
    r#"
CREATE INDEX entries_counts ON entries(feed_id, read, starred, archived);
"#,
    // 13: full-text search over titles and content as plain text. The
    // table only stores the index (rows are inserted from Rust, since the
    // HTML has to be turned into text first); deletes follow the entries,
    // including cascades. Existing entries are indexed by `index_for_search`.
    r#"
CREATE VIRTUAL TABLE entries_fts USING fts5(
    title, body,
    content = '', contentless_delete = 1,
    tokenize = 'porter unicode61 remove_diacritics 2'
);
CREATE TRIGGER entries_fts_delete AFTER DELETE ON entries BEGIN
    DELETE FROM entries_fts WHERE rowid = old.id;
END;
"#,
    // 14: tags are applied automatically ('auto') instead of waiting to be
    // accepted, and can be muted (only ever suggested). Pending suggestions
    // become auto tags the way new ones would: keywords only for tags
    // already in use, and not for tags the user mostly rejected.
    r#"
ALTER TABLE tags ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
UPDATE entry_tags SET state = 'auto'
WHERE state = 'suggested'
  AND (source != 'keyword'
       OR tag_id IN (SELECT tag_id FROM feed_tags)
       OR tag_id IN (SELECT tag_id FROM entry_tags WHERE state = 'accepted'))
  AND tag_id NOT IN (
    SELECT tag_id FROM entry_tags
    WHERE source != 'user' AND state != 'suggested'
    GROUP BY tag_id
    HAVING COUNT(*) >= 5 AND 2 * SUM(state = 'rejected') > COUNT(*));
"#,
    // 15: look tags up by `tag_key` (see `TAG_KEY_SQL`), so "machine-learning"
    // finds "Machine Learning".
    r#"
CREATE INDEX tags_key ON tags (lower(replace(replace(name, '-', ' '), '_', ' ')));
"#,
    // 16: tags are looked up by a stored `key` (`model::tag_key`), which
    // also ignores plurals ("Video Games" is "video game"): SQL can't
    // compute that, so `Db::open` fills it in. Replaces 15's index.
    r#"
DROP INDEX tags_key;
ALTER TABLE tags ADD COLUMN key TEXT;
CREATE INDEX tags_by_key ON tags (key);
"#,
    // 17: entries' own <category> values, kept apart from their tags so
    // `dear retag` can recompute category tags (even after they were
    // turned off and on again). Entries stored before this have only their
    // category tags to go on.
    r#"
CREATE TABLE entry_categories (
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    name     TEXT NOT NULL,
    PRIMARY KEY (entry_id, name)
) WITHOUT ROWID;
INSERT OR IGNORE INTO entry_categories (entry_id, name)
    SELECT et.entry_id, t.name FROM entry_tags et JOIN tags t ON t.id = et.tag_id
    WHERE et.source = 'category';
"#,
    // 18: each entry's keyword terms, stored with it (and gone with it), so
    // document frequencies are a count of rows and can't drift. Replaces
    // `term_df` and its document counter; `Db::open` fills it in (see
    // `recount_terms`).
    r#"
CREATE TABLE entry_terms (
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    term     TEXT NOT NULL,
    count    INTEGER NOT NULL,
    PRIMARY KEY (entry_id, term)
) WITHOUT ROWID;
CREATE INDEX entry_terms_term ON entry_terms (term);
DROP TABLE term_df;
DELETE FROM counters WHERE name = 'keyword_docs';
"#,
    // 19: when an entry was deleted, so a tombstone can be dropped once its
    // feed stops listing the entry (see `forget_deleted`). NULL: deleted
    // before this was recorded.
    r#"
ALTER TABLE deleted_entries ADD COLUMN deleted_at TEXT;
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

/// Two tags and how many entries each has, and both (see `Db::tag_pairs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagPair {
    pub a: String,
    pub b: String,
    pub a_entries: i64,
    pub b_entries: i64,
    pub both: i64,
    /// Feeds the shared entries come from.
    pub feeds: i64,
}

/// Feeds without a title use their URL, which `record_success` later replaces
/// with the feed's own title.
fn title_or_url<'a>(title: &'a str, url: &'a str) -> &'a str {
    match title.trim() {
        "" => url,
        t => t,
    }
}

const FEED_ORDER: &str = "ORDER BY f.title COLLATE NOCASE, f.id";

/// Ids of feeds with the tag named `?1` (case-insensitive).
const FEEDS_WITH_TAG: &str = "SELECT ft.feed_id FROM feed_tags ft \
     JOIN tags t ON t.id = ft.tag_id WHERE t.name = ?1";

/// The oldest tag stored with `key`.
fn tag_by_key(conn: &Connection, key: &str) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT id, name FROM tags WHERE key = ?1 ORDER BY id LIMIT 1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// The stored tag `name` is the same tag as: one with that name (ignoring
/// ASCII case, like the `name` column), else one with its key (see
/// `model::tag_key`), else `name` itself when there is none yet. A
/// lowercase acronym plural
/// ("apis") is the acronym's tag when there is one ("API"): its key keeps
/// the s, since by spelling alone it could be a word like "analysis".
fn resolve_tag(conn: &Connection, name: &str) -> rusqlite::Result<String> {
    let same_name: Option<String> = conn
        .query_row("SELECT name FROM tags WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?;
    if let Some(found) = same_name {
        return Ok(found);
    }
    let key = tag_key(name);
    if let Some((_, found)) = tag_by_key(conn, &key)? {
        return Ok(found);
    }
    if let Some(stem) = key.strip_suffix('s')
        && let Some((_, found)) = tag_by_key(conn, stem)?
        && ends_in_acronym(&found)
    {
        return Ok(found);
    }
    Ok(name.to_string())
}

/// The tag `name` is (see `resolve_tag`), created if there is none: its id
/// and stored name. A new acronym tag ("API") takes over a tag stored as its
/// lowercase plural ("apis"), renaming it.
fn ensure_tag(conn: &Connection, name: &str) -> rusqlite::Result<(i64, String)> {
    let name = resolve_tag(conn, name)?;
    let key = tag_key(&name);
    if ends_in_acronym(&name)
        && tag_by_key(conn, &key)?.is_none()
        && let Some((id, plural)) = tag_by_key(conn, &format!("{key}s"))?
        && !ends_in_acronym(&plural)
    {
        conn.execute(
            "UPDATE tags SET name = ?2, key = ?3 WHERE id = ?1",
            params![id, name, key],
        )?;
        return Ok((id, name));
    }
    conn.execute(
        "INSERT OR IGNORE INTO tags (name, key) VALUES (?1, ?2)",
        params![name, key],
    )?;
    // The stored spelling, should the name column have matched another case.
    conn.query_row("SELECT id, name FROM tags WHERE name = ?1", [&name], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
}

/// Share of feed `feed_id`'s entries whose title or text contains `text`
/// (as a phrase, stemmed like search), from the search index; 0 for feeds
/// with fewer than `BOILERPLATE_MIN_ENTRIES` entries.
fn feed_share(conn: &Connection, feed_id: i64, text: &str) -> rusqlite::Result<f64> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entries WHERE feed_id = ?1",
        [feed_id],
        |r| r.get(0),
    )?;
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if total < BOILERPLATE_MIN_ENTRIES || words.is_empty() {
        return Ok(0.0);
    }
    let phrase = format!("\"{}\"", words.join(" "));
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid \
         WHERE entries_fts MATCH ?1 AND e.feed_id = ?2",
        params![phrase, feed_id],
        |r| r.get(0),
    )?;
    Ok(n as f64 / total as f64)
}

/// `Db::rename_tag` inside a transaction: `None` if there is no tag `old`,
/// else how many feeds had it.
fn rename_in(tx: &Connection, old: &str, new: Option<&str>) -> Result<Option<usize>> {
    let id = |name: &str| -> Result<Option<i64>> {
        Ok(tx
            .query_row("SELECT id FROM tags WHERE name = ?1", [name], |r| r.get(0))
            .optional()?)
    };
    let Some(old_id) = id(old)? else {
        return Ok(None);
    };
    let n: i64 = tx.query_row(
        "SELECT COUNT(*) FROM feed_tags WHERE tag_id = ?1",
        [old_id],
        |r| r.get(0),
    )?;
    match new.and_then(tag_name) {
        // Removing: off its feeds, and rejected on its entries, so refreshes
        // don't bring it back. The tag stays (if anything still refers to
        // it) with its rejections and mute; `prune_tags` drops it otherwise.
        None => {
            tx.execute("DELETE FROM feed_tags WHERE tag_id = ?1", [old_id])?;
            tx.execute(
                "UPDATE entry_tags SET state = 'rejected' WHERE tag_id = ?1",
                [old_id],
            )?;
            prune_tags(tx)?;
        }
        // Renaming onto a name that is the same tag as another (by
        // `tag_key`) merges into that one.
        Some(new) => match id(&resolve_tag(tx, &new)?)? {
            Some(target) if target != old_id => {
                tx.execute(
                    "INSERT OR IGNORE INTO feed_tags (feed_id, tag_id) \
                     SELECT feed_id, ?2 FROM feed_tags WHERE tag_id = ?1",
                    params![old_id, target],
                )?;
                // Where an entry has both, the stronger decision stands: the
                // user's (accepted or rejected) over dear's (auto) over a
                // suggestion; on a tie, the target's.
                tx.execute(
                    &format!(
                        "INSERT INTO entry_tags (entry_id, tag_id, state, source) \
                         SELECT entry_id, ?2, state, source FROM entry_tags WHERE tag_id = ?1 \
                         ON CONFLICT (entry_id, tag_id) DO UPDATE \
                           SET state = excluded.state, source = excluded.source \
                           WHERE {} > {}",
                        state_rank("excluded.state"),
                        state_rank("state")
                    ),
                    params![old_id, target],
                )?;
                tx.execute(
                    "UPDATE tags SET muted = 1 WHERE id = ?2 \
                     AND (SELECT muted FROM tags WHERE id = ?1) = 1",
                    params![old_id, target],
                )?;
                tx.execute("DELETE FROM tags WHERE id = ?1", [old_id])?;
            }
            // Same tag (perhaps a change of case), or a new name.
            _ => {
                tx.execute(
                    "UPDATE tags SET name = ?2, key = ?3 WHERE id = ?1",
                    params![old_id, new, tag_key(&new)],
                )?;
            }
        },
    }
    Ok(Some(usize::try_from(n).unwrap_or_default()))
}

/// How strong an entry tag `state` (an SQL expression) is, for merging.
fn state_rank(state: &str) -> String {
    format!(
        "(CASE {state} WHEN 'accepted' THEN 2 WHEN 'rejected' THEN 2 \
         WHEN 'auto' THEN 1 ELSE 0 END)"
    )
}

/// Feeds need this many entries before words can be their boilerplate.
const BOILERPLATE_MIN_ENTRIES: i64 = 10;
/// A word in more than this share of a feed's entries is its boilerplate.
const BOILERPLATE_SHARE: f64 = 0.4;

/// Note that the user's tagging changed (see `Db::tag_model_version`).
fn bump_tag_model(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO counters (name, value) VALUES (?1, 1) \
         ON CONFLICT (name) DO UPDATE SET value = value + 1",
        [TAG_MODEL_VERSION],
    )?;
    Ok(())
}

/// Turn what the user typed into an FTS5 query: every word must match;
/// `"quoted words"` match as a phrase and `word*` as a prefix. Words are
/// stemmed (Porter), prefixes too, so a prefix ending in "y" can miss
/// (`asy*` becomes `asi*`). Everything is
/// quoted, so FTS operators and punctuation can't cause syntax errors.
/// `None` if there is nothing to search for.
pub fn fts_query(input: &str) -> Option<String> {
    let mut terms = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find(|c: char| !c.is_whitespace()) {
        rest = &rest[start..];
        let (raw, phrase, next) = match rest.strip_prefix('"') {
            Some(inner) => {
                let end = inner.find('"').unwrap_or(inner.len());
                (&inner[..end], true, inner.get(end + 1..).unwrap_or(""))
            }
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], false, &rest[end..])
            }
        };
        rest = next;
        let (word, prefix) = match raw.strip_suffix('*') {
            Some(w) if !phrase => (w, true),
            _ => (raw, false),
        };
        if word.chars().any(char::is_alphanumeric) {
            let quoted = format!("\"{}\"", word.replace('"', "\"\""));
            terms.push(if prefix { format!("{quoted}*") } else { quoted });
        }
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Remove tags nothing uses any more. Tags with only rejected suggestions
/// are kept, so the rejection is remembered, and so are muted tags.
fn prune_tags(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM tags WHERE muted = 0 AND id NOT IN (SELECT tag_id FROM feed_tags) \
         AND id NOT IN (SELECT tag_id FROM entry_tags)",
        [],
    )?;
    Ok(())
}

/// Tag `t` is in use: on a feed, or on an entry (accepted or applied
/// automatically; tags only ever suggested or rejected aren't).
const IN_USE: &str = "(EXISTS (SELECT 1 FROM feed_tags WHERE tag_id = t.id) \
     OR EXISTS (SELECT 1 FROM entry_tags WHERE tag_id = t.id \
                AND state IN ('accepted', 'auto')))";

/// Entry tags the user chose (accepted, or added), the ones learning from
/// "your tags" goes by: not those an `accept` rule applied, or their
/// implications.
const BY_USER: &str = "WHERE state = 'accepted' AND source = 'user'";

/// Ids of entries tagged `?1` directly (accepted or applied automatically).
const ENTRIES_WITH_TAG: &str = "SELECT et.entry_id FROM entry_tags et \
     JOIN tags t ON t.id = et.tag_id WHERE t.name = ?1 AND et.state IN ('accepted', 'auto')";

/// Entry tags that count as decided by dear: applied automatically, or
/// suggested and then accepted or rejected (tags the user added don't
/// count). `?1` is the tag id; `?2` a feed id to limit it to, or NULL.
/// Driven by the tag's own rows (the `entry_tags_tag` index), joining each to
/// its entry for the feed, rather than by the feed's entries.
const AUTO_STATS: &str = "SELECT COUNT(*), COALESCE(SUM(et.state = 'rejected'), 0) \
     FROM entry_tags et JOIN entries e ON e.id = et.entry_id \
     WHERE et.tag_id = ?1 AND et.source != 'user' AND et.state != 'suggested' \
       AND (?2 IS NULL OR e.feed_id = ?2)";

fn auto_stats(conn: &Connection, tag_id: i64, feed_id: Option<i64>) -> rusqlite::Result<AutoStats> {
    conn.query_row(AUTO_STATS, params![tag_id, feed_id], |r| {
        Ok(AutoStats {
            applied: r.get(0)?,
            removed: r.get(1)?,
        })
    })
}

/// Whether a suggestion of tag `tag_id` from `source` for entry `entry_id`
/// of `feed_id` may be applied without asking. Not for muted tags, nor for
/// tags the user mostly removes (from this feed if there's enough to go on,
/// else anywhere). Keywords are just words, so they are only applied when
/// they name a tag that is already in use.
fn may_auto(
    conn: &Connection,
    tag_id: i64,
    entry_id: i64,
    feed_id: i64,
    source: TagSource,
) -> rusqlite::Result<bool> {
    let muted: bool = conn.query_row("SELECT muted FROM tags WHERE id = ?1", [tag_id], |r| {
        r.get(0)
    })?;
    if muted {
        return Ok(false);
    }
    if source == TagSource::Keyword {
        let in_use: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM feed_tags WHERE tag_id = ?1) \
                 OR EXISTS (SELECT 1 FROM entry_tags WHERE tag_id = ?1 AND entry_id != ?2 \
                            AND state IN ('accepted', 'auto'))",
            params![tag_id, entry_id],
            |r| r.get(0),
        )?;
        if !in_use {
            return Ok(false);
        }
    }
    let here = auto_stats(conn, tag_id, Some(feed_id))?;
    let stats = if here.known() {
        here
    } else {
        auto_stats(conn, tag_id, None)?
    };
    Ok(!stats.demoted())
}

/// Record suggestions for one entry. New tags are applied automatically
/// (see `may_auto`), or else suggested; `accept` rules apply theirs as
/// accepted. An existing decision is never undone, but a tag can move up:
/// suggested to auto or accepted, auto to accepted. Tags the entry's feed
/// already has are skipped.
fn add_suggestions(
    conn: &Connection,
    entry_id: i64,
    feed_id: i64,
    suggestions: &[Suggestion],
) -> Result<usize> {
    Ok(add_suggestions_ids(conn, entry_id, feed_id, suggestions)?.0)
}

/// `add_suggestions`, also returning the ids of the suggested tags.
fn add_suggestions_ids(
    conn: &Connection,
    entry_id: i64,
    feed_id: i64,
    suggestions: &[Suggestion],
) -> Result<(usize, Vec<i64>)> {
    let mut added = 0;
    let mut ids = Vec::new();
    // Plugins and feeds could send any number; a handful is plenty.
    for s in suggestions.iter().take(MAX_SUGGESTIONS) {
        let Some(name) = tag_name(&s.tag) else {
            continue;
        };
        let (tag_id, _) = ensure_tag(conn, &name)?;
        ids.push(tag_id);
        let state = if s.accept {
            TagState::Accepted
        } else if may_auto(conn, tag_id, entry_id, feed_id, s.source)? {
            TagState::Auto
        } else {
            TagState::Suggested
        };
        added += conn.execute(
            "INSERT INTO entry_tags (entry_id, tag_id, state, source) \
             SELECT ?1, ?2, ?3, ?4 \
             WHERE NOT EXISTS (SELECT 1 FROM feed_tags WHERE feed_id = ?5 AND tag_id = ?2) \
             ON CONFLICT (entry_id, tag_id) DO UPDATE \
               SET state = excluded.state, source = excluded.source \
               WHERE (state = 'suggested' AND excluded.state IN ('auto', 'accepted')) \
                  OR (state = 'auto' AND excluded.state = 'accepted')",
            params![entry_id, tag_id, state.as_str(), s.source.as_str(), feed_id],
        )?;
    }
    Ok((added, ids))
}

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
        tags: Vec::new(), // filled in by `attach_tags`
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
        tags: Vec::new(),      // filled in by `attach_entry_tags`
        suggested: Vec::new(), // likewise
    })
}

/// Columns of an entry; `{content}` is the content column, or `''` for lists.
const ENTRY_SELECT: &str = "SELECT e.id, e.feed_id, f.title AS feed_title, e.guid, e.title, \
     e.link, e.author, e.published, {content} AS content, e.read, e.starred, e.archived \
     FROM entries e JOIN feeds f ON f.id = e.feed_id";

const LIFETIME_READ: &str = "lifetime_read";
/// The `keywords::VERSION` the stored `entry_terms` were counted with.
const TERMS_VERSION: &str = "keyword_terms_version";
/// The `model::TAG_KEY_VERSION` stored tag keys were computed with.
const TAG_KEYS: &str = "tag_key_version";
/// Most tag suggestions stored per entry at a time.
const MAX_SUGGESTIONS: usize = 50;
const SEARCH_INSERT: &str = "INSERT INTO entries_fts (rowid, title, body) VALUES (?1, ?2, ?3)";
const INSERT_TERM: &str = "INSERT INTO entry_terms (entry_id, term, count) VALUES (?1, ?2, ?3)";
/// Bumped whenever the user changes tags, so learned profiles are rebuilt.
const TAG_MODEL_VERSION: &str = "tag_model_version";

/// Set `read` on entries (un-archiving those marked unread), counting
/// newly read ones in the lifetime total. Returns how many changed.
fn set_read_in(conn: &Connection, entry_ids: &[i64], read: bool) -> Result<usize> {
    let mut stmt = conn.prepare_cached(
        "UPDATE entries SET read = ?2, archived = archived AND ?2 \
         WHERE id = ?1 AND read != ?2",
    )?;
    let mut n = 0;
    for &id in entry_ids {
        n += stmt.execute(params![id, read])?;
    }
    if read {
        bump_counter(conn, LIFETIME_READ, n)?;
    }
    Ok(n)
}

fn bump_counter(conn: &Connection, name: &str, by: usize) -> Result<()> {
    if by == 0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO counters (name, value) VALUES (?1, ?2) \
         ON CONFLICT (name) DO UPDATE SET value = value + excluded.value",
        params![name, i64::try_from(by)?],
    )?;
    Ok(())
}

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
        db.index_for_search().context("building the search index")?;
        db.recount_terms()
            .context("recounting keyword statistics")?;
        db.fill_tag_keys().context("computing tag keys")?;
        Ok(db)
    }

    /// Add entries missing from the search index (on every open; cheap when
    /// none are missing). Under the write lock, so two dear processes don't
    /// both do it.
    /// Recount every entry's terms when `keywords::terms` changed since they
    /// were counted (see `keywords::VERSION`), so old and new entries are
    /// counted alike.
    fn recount_terms(&self) -> Result<()> {
        if self.counter(TERMS_VERSION)? == crate::keywords::VERSION {
            return Ok(());
        }
        // Count outside the write lock: it's the slow part.
        let mut counted: Vec<(i64, Vec<(String, u32)>)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, title, content FROM entries")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let (title, content): (String, String) = (r.get(1)?, r.get(2)?);
                counted.push((r.get(0)?, crate::keywords::terms(&title, &content)));
            }
        }
        let tx = self.write_tx()?;
        tx.execute("DELETE FROM entry_terms", [])?;
        {
            let mut insert = tx.prepare(INSERT_TERM)?;
            for (id, terms) in &counted {
                for (term, n) in terms {
                    insert.execute(params![id, term, n])?;
                }
            }
        }
        tx.execute(
            "INSERT INTO counters (name, value) VALUES (?1, ?2) \
             ON CONFLICT (name) DO UPDATE SET value = excluded.value",
            params![TERMS_VERSION, crate::keywords::VERSION],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Compute `tags.key` where it's missing (tags from migrations, or an
    /// older dear) or was computed by an older `tag_key`. Tags that now
    /// share a key are merged by `merge_tags`.
    fn fill_tag_keys(&self) -> Result<()> {
        let stale = self.counter(TAG_KEYS)? != TAG_KEY_VERSION;
        let tx = self.write_tx()?;
        let rows: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(if stale {
                "SELECT id, name FROM tags"
            } else {
                "SELECT id, name FROM tags WHERE key IS NULL"
            })?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (id, name) in rows {
            tx.execute(
                "UPDATE tags SET key = ?2 WHERE id = ?1",
                params![id, tag_key(&name)],
            )?;
        }
        tx.execute(
            "INSERT INTO counters (name, value) VALUES (?1, ?2) \
             ON CONFLICT (name) DO UPDATE SET value = excluded.value",
            params![TAG_KEYS, TAG_KEY_VERSION],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn index_for_search(&self) -> Result<()> {
        let tx = self.write_tx()?;
        {
            // Anything not indexed yet: entries from before search existed,
            // or inserted by an older dear still running during an upgrade.
            let mut stmt = tx.prepare(
                "SELECT id, title, content FROM entries \
                 WHERE id NOT IN (SELECT rowid FROM entries_fts)",
            )?;
            let mut insert = tx.prepare(SEARCH_INSERT)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let (id, title, content): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
                insert.execute(params![id, title, plain_text(&content)])?;
            }
        }
        tx.commit()?;
        Ok(())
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
        let tx = self.write_tx()?;
        let n = tx.execute("DELETE FROM feeds WHERE id = ?1", [id])?;
        if n == 0 {
            bail!("no feed with id {id}");
        }
        prune_tags(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn feed(&self, id: i64) -> Result<Option<Feed>> {
        let feed = self
            .conn
            .query_row("SELECT * FROM feeds WHERE id = ?1", [id], feed_from_row)
            .optional()?;
        let mut feeds: Vec<Feed> = feed.into_iter().collect();
        self.attach_tags(feeds.iter_mut())?;
        Ok(feeds.pop())
    }

    /// All feeds, by title, with their tags.
    pub fn feeds(&self) -> Result<Vec<Feed>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT * FROM feeds f {FEED_ORDER}"))?;
        let rows = stmt.query_map([], feed_from_row)?;
        let mut feeds: Vec<Feed> = rows.collect::<rusqlite::Result<_>>()?;
        self.attach_tags(feeds.iter_mut())?;
        Ok(feeds)
    }

    /// Fill in each feed's tags, sorted by name.
    fn attach_tags<'a>(&self, feeds: impl Iterator<Item = &'a mut Feed>) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT ft.feed_id, t.name FROM feed_tags ft JOIN tags t ON t.id = ft.tag_id \
             ORDER BY t.name COLLATE NOCASE",
        )?;
        let mut by_feed: HashMap<i64, Vec<String>> = HashMap::new();
        for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (feed_id, name) = row?;
            by_feed.entry(feed_id).or_default().push(name);
        }
        for feed in feeds {
            feed.tags = by_feed.remove(&feed.id).unwrap_or_default();
        }
        Ok(())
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
        let mut summaries: Vec<FeedSummary> = rows.collect::<rusqlite::Result<_>>()?;
        self.attach_tags(summaries.iter_mut().map(|s| &mut s.feed))?;
        Ok(summaries)
    }

    /// Replace a feed's tags. Names are tidied with [`tag_name`]; tags left
    /// without feeds are removed.
    pub fn set_feed_tags(&self, feed_id: i64, tags: &[String]) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute("DELETE FROM feed_tags WHERE feed_id = ?1", [feed_id])?;
        for name in tags.iter().filter_map(|t| tag_name(t)) {
            let (tag_id, _) = ensure_tag(&tx, &name)?;
            tx.execute(
                "INSERT OR IGNORE INTO feed_tags (feed_id, tag_id) VALUES (?1, ?2)",
                params![feed_id, tag_id],
            )?;
        }
        prune_tags(&tx)?;
        bump_tag_model(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Rename tag `old` on every feed that has it; `None` or blank removes
    /// it. Renaming onto an existing tag merges the two (keeping that tag's
    /// collapsed state); otherwise the collapsed state carries over. Returns
    /// how many feeds had the tag.
    pub fn rename_tag(&self, old: &str, new: Option<&str>) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = rename_in(&tx, old, new)?.unwrap_or(0);
        bump_tag_model(&tx)?;
        tx.commit()?;
        Ok(n)
    }

    /// Merge every tag in `sources` into `target`, as renaming each onto it
    /// would, in one transaction. Returns how many were merged (sources
    /// that are gone, or are `target` itself, don't count).
    pub fn merge_tags_into(&self, sources: &[String], target: &str) -> Result<usize> {
        let tx = self.write_tx()?;
        let mut n = 0;
        for old in sources.iter().filter(|s| *s != target) {
            if rename_in(&tx, old, Some(target))?.is_some() {
                n += 1;
            }
        }
        bump_tag_model(&tx)?;
        tx.commit()?;
        Ok(n)
    }

    /// Every tag in use (by a feed, or on an entry), and muted ones, with
    /// counts over the entries it covers, sorted by name.
    pub fn tag_summaries(&self) -> Result<Vec<TagSummary>> {
        let mut stmt = self.conn.prepare(&format!(
            // `read` comes along in `tagged`, so the feed side is answered
            // from the `entries_counts` index without touching rows.
            "WITH tagged (tag_id, entry_id, read) AS ( \
               SELECT ft.tag_id, e.id, e.read FROM feed_tags ft \
                 JOIN entries e ON e.feed_id = ft.feed_id \
               UNION \
               SELECT et.tag_id, et.entry_id, e.read FROM entry_tags et \
                 JOIN entries e ON e.id = et.entry_id WHERE et.state IN ('accepted', 'auto')) \
             SELECT t.name, t.collapsed, COUNT(tagged.entry_id), \
               COALESCE(SUM(CASE WHEN tagged.read = 0 THEN 1 ELSE 0 END), 0) \
             FROM tags t \
               LEFT JOIN tagged ON tagged.tag_id = t.id \
             WHERE {IN_USE} OR t.muted = 1 \
             GROUP BY t.id ORDER BY t.name COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(TagSummary {
                name: r.get(0)?,
                collapsed: r.get(1)?,
                total: r.get(2)?,
                unread: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every tag for the Tags tab: `tag_summaries` plus how many feeds have
    /// it, whether it's muted, how automatic tagging went, and its newest
    /// entry. Sorted by name.
    pub fn tag_list(&self) -> Result<Vec<TagInfo>> {
        let mut extra: HashMap<String, (i64, bool, AutoStats, Option<String>)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                // Auto stats for every tag at once (see `AUTO_STATS`).
                "SELECT t.name, t.muted, \
                   (SELECT COUNT(*) FROM feed_tags WHERE tag_id = t.id), \
                   (SELECT MAX(COALESCE(e.published, e.fetched_at)) FROM entries e \
                    WHERE e.feed_id IN (SELECT feed_id FROM feed_tags WHERE tag_id = t.id) \
                       OR e.id IN (SELECT entry_id FROM entry_tags WHERE tag_id = t.id \
                                   AND state IN ('accepted', 'auto'))), \
                   COALESCE(a.applied, 0), COALESCE(a.removed, 0) \
                 FROM tags t LEFT JOIN ( \
                   SELECT tag_id, COUNT(*) AS applied, SUM(state = 'rejected') AS removed \
                   FROM entry_tags WHERE source != 'user' AND state != 'suggested' \
                   GROUP BY tag_id) a ON a.tag_id = t.id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    AutoStats {
                        applied: r.get(4)?,
                        removed: r.get(5)?,
                    },
                ))
            })?;
            for row in rows {
                let (name, muted, feeds, latest, auto) = row?;
                extra.insert(name, (feeds, muted, auto, latest));
            }
        }
        Ok(self
            .tag_summaries()?
            .into_iter()
            .map(|summary| {
                let (feeds, muted, auto, latest) = extra.remove(&summary.name).unwrap_or_default();
                TagInfo {
                    summary,
                    feeds,
                    muted,
                    auto,
                    latest,
                }
            })
            .collect())
    }

    /// Mute or unmute tag `name`. A muted tag is only ever suggested, never
    /// applied automatically; muting turns the entries it was applied to
    /// automatically back into suggestions. Returns how many entries that
    /// was (0 if there is no such tag).
    pub fn set_tag_muted(&self, name: &str, muted: bool) -> Result<usize> {
        let tx = self.write_tx()?;
        let Some(id) = tx
            .query_row("SELECT id FROM tags WHERE name = ?1", [name], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
        else {
            return Ok(0);
        };
        tx.execute(
            "UPDATE tags SET muted = ?2 WHERE id = ?1",
            params![id, muted],
        )?;
        let n = if muted {
            tx.execute(
                "UPDATE entry_tags SET state = 'suggested' WHERE tag_id = ?1 AND state = 'auto'",
                [id],
            )?
        } else {
            0
        };
        prune_tags(&tx)?;
        tx.commit()?;
        Ok(n)
    }

    /// Store suggestions for entries of `feed_id`, found by guid (entries
    /// that weren't stored, e.g. deleted ones, are skipped). Returns how
    /// many tags were added.
    pub fn suggest_tags(&self, feed_id: i64, by_guid: &[(&str, Vec<Suggestion>)]) -> Result<usize> {
        let tx = self.write_tx()?;
        let mut added = 0;
        for (guid, suggestions) in by_guid {
            let id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM entries WHERE feed_id = ?1 AND guid = ?2",
                    params![feed_id, guid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                added += add_suggestions(&tx, id, feed_id, suggestions)?;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    /// Id of the entry with `guid` in feed `feed_id`, if stored.
    pub fn entry_id(&self, feed_id: i64, guid: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM entries WHERE feed_id = ?1 AND guid = ?2",
                params![feed_id, guid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Store suggestions for one entry (see `suggest_tags`).
    pub fn suggest_entry_tags(
        &self,
        entry_id: i64,
        feed_id: i64,
        suggestions: &[Suggestion],
    ) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = add_suggestions(&tx, entry_id, feed_id, suggestions)?;
        tx.commit()?;
        Ok(n)
    }

    /// All tags on an entry, including rejected ones, sorted by name.
    pub fn entry_tags(&self, entry_id: i64) -> Result<Vec<EntryTag>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.name, et.state, et.source FROM entry_tags et \
             JOIN tags t ON t.id = et.tag_id WHERE et.entry_id = ?1 \
             ORDER BY t.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([entry_id], |r| {
            Ok(EntryTag {
                tag: r.get(0)?,
                state: TagState::from_db(&r.get::<_, String>(1)?),
                source: TagSource::from_db(&r.get::<_, String>(2)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Set a tag's state on an entry, adding the tag (with `source`) if the
    /// entry doesn't have it yet. Rejecting an accepted tag removes it and
    /// keeps it from being suggested again.
    pub fn set_entry_tag(
        &self,
        entry_id: i64,
        tag: &str,
        state: TagState,
        source: TagSource,
    ) -> Result<()> {
        let Some(name) = tag_name(tag) else {
            bail!("tag name is empty");
        };
        let tx = self.write_tx()?;
        let (tag_id, _) = ensure_tag(&tx, &name)?;
        tx.execute(
            "INSERT INTO entry_tags (entry_id, tag_id, state, source) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (entry_id, tag_id) DO UPDATE SET state = excluded.state",
            params![entry_id, tag_id, state.as_str(), source.as_str()],
        )?;
        bump_tag_model(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Re-run `suggest` over every stored entry. It gets each entry (with
    /// its stored categories and the tags the user gave it) and a test for
    /// its feed's boilerplate (see `is_boilerplate`). What it returns is
    /// added (or upgrades what's there, as on a refresh); then the category,
    /// rule, keyword, learned and implied tags the user hasn't decided on
    /// (suggested or auto) that it no longer returns are removed. Accepted
    /// and rejected tags are kept. Nothing is removed before everything is
    /// added, so whether a tag is applied (`may_auto`) is judged on the
    /// full history, the same for every entry.
    /// Returns how many tags were suggested or applied.
    pub fn retag(
        &self,
        suggest: impl Fn(&Subject<'_>, &dyn Fn(&str) -> bool) -> Vec<Suggestion>,
    ) -> Result<usize> {
        // Work everything out first, without the write lock (it's the slow
        // part, and other dear processes need to write meanwhile).
        let mut work = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT e.id, e.feed_id, e.title, e.content, e.link, e.author, f.url, f.title, \
                   (SELECT group_concat(name, char(31)) FROM entry_categories \
                    WHERE entry_id = e.id), \
                   (SELECT group_concat(t.name, char(31)) FROM entry_tags et \
                    JOIN tags t ON t.id = et.tag_id \
                    WHERE et.entry_id = e.id AND et.state = 'accepted') \
                 FROM entries e JOIN feeds f ON f.id = e.feed_id",
            )?;
            let mut rows = stmt.query([])?;
            let list = |v: Option<String>| -> Vec<String> {
                v.map(|c| c.split('\u{1f}').map(str::to_string).collect())
                    .unwrap_or_default()
            };
            while let Some(r) = rows.next()? {
                let categories = list(r.get(8)?);
                let tags = list(r.get(9)?);
                let (entry_id, feed_id): (i64, i64) = (r.get(0)?, r.get(1)?);
                let (title, content): (String, String) = (r.get(2)?, r.get(3)?);
                let (link, author): (Option<String>, Option<String>) = (r.get(4)?, r.get(5)?);
                let (feed_url, feed_title): (String, String) = (r.get(6)?, r.get(7)?);
                let subject = Subject {
                    title: &title,
                    content: &content,
                    link: link.as_deref(),
                    author: author.as_deref(),
                    feed_url: &feed_url,
                    feed_title: &feed_title,
                    categories: &categories,
                    tags: &tags,
                };
                let boilerplate = |text: &str| {
                    feed_share(&self.conn, feed_id, text).is_ok_and(|s| s > BOILERPLATE_SHARE)
                };
                work.push((entry_id, feed_id, suggest(&subject, &boilerplate)));
            }
        }
        let tx = self.write_tx()?;
        let mut added = 0;
        let mut keep: Vec<(i64, Vec<i64>)> = Vec::with_capacity(work.len());
        for (entry_id, feed_id, suggestions) in work {
            // Deleted (by cleanup, say) since it was read.
            let exists: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM entries WHERE id = ?1)",
                [entry_id],
                |r| r.get(0),
            )?;
            if !exists {
                continue;
            }
            let (n, ids) = add_suggestions_ids(&tx, entry_id, feed_id, &suggestions)?;
            added += n;
            keep.push((entry_id, ids));
        }
        {
            let mut undecided = tx.prepare(
                "SELECT tag_id FROM entry_tags WHERE entry_id = ?1 \
                 AND state IN ('suggested', 'auto') \
                 AND source IN ('category', 'rule', 'keyword', 'learned', 'implied')",
            )?;
            let mut delete =
                tx.prepare("DELETE FROM entry_tags WHERE entry_id = ?1 AND tag_id = ?2")?;
            for (entry_id, ids) in keep {
                let stale: Vec<i64> = undecided
                    .query_map([entry_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<i64>>>()?
                    .into_iter()
                    .filter(|id| !ids.contains(id))
                    .collect();
                for tag_id in stale {
                    delete.execute(params![entry_id, tag_id])?;
                }
            }
        }
        prune_tags(&tx)?;
        tx.commit()?;
        Ok(added)
    }

    /// Whether `text` is boilerplate of feed `feed_id`: in more than
    /// `BOILERPLATE_SHARE` of its entries (once it has enough of them).
    pub fn is_boilerplate(&self, feed_id: i64, text: &str) -> Result<bool> {
        Ok(feed_share(&self.conn, feed_id, text)? > BOILERPLATE_SHARE)
    }

    /// How tags occur together, for proposing `[tags.implies]`: for each
    /// ordered pair `(a, b)` of tags sharing an entry, with `a` on at least
    /// `min` entries. Entries count for a tag through its feeds or when the
    /// user tagged them (not automatic tags: they are dear's own guesses).
    pub fn tag_pairs(&self, min: i64) -> Result<Vec<TagPair>> {
        let mut stmt = self.conn.prepare(&format!(
            "WITH tagged (tag_id, entry_id) AS ( \
               SELECT ft.tag_id, e.id FROM feed_tags ft JOIN entries e ON e.feed_id = ft.feed_id \
               UNION \
               SELECT tag_id, entry_id FROM entry_tags {BY_USER}), \
             counts AS (SELECT tag_id, COUNT(*) AS n FROM tagged GROUP BY tag_id) \
             SELECT ta.name, tb.name, ca.n, cb.n, COUNT(*), COUNT(DISTINCT e.feed_id) \
             FROM tagged a \
               JOIN tagged b ON b.entry_id = a.entry_id AND b.tag_id != a.tag_id \
               JOIN entries e ON e.id = a.entry_id \
               JOIN counts ca ON ca.tag_id = a.tag_id \
               JOIN counts cb ON cb.tag_id = b.tag_id \
               JOIN tags ta ON ta.id = a.tag_id \
               JOIN tags tb ON tb.id = b.tag_id \
             WHERE ca.n >= ?1 \
             GROUP BY a.tag_id, b.tag_id \
             ORDER BY ta.name COLLATE NOCASE, tb.name COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([min], |r| {
            Ok(TagPair {
                a: r.get(0)?,
                b: r.get(1)?,
                a_entries: r.get(2)?,
                b_entries: r.get(3)?,
                both: r.get(4)?,
                feeds: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Names of tags in use: on a feed, or on an entry (accepted or
    /// automatic). Tags only ever suggested or rejected aren't.
    pub fn tags_in_use(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT name FROM tags t WHERE {IN_USE} ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Names of every stored tag, oldest first.
    pub fn tag_names(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT name FROM tags ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Merge tags that are the same by `tag_key` ("Machine Learning" and
    /// "machine-learning", from before tags were looked up that way) into
    /// the oldest, and each `(alias, tag)` into its tag. Returns how many
    /// tags were merged away.
    pub fn merge_tags<'a>(
        &self,
        aliases: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<usize> {
        let names = self.tag_names()?;
        let mut first: HashMap<String, &str> = HashMap::new();
        let mut merges: Vec<(String, String)> = Vec::new();
        for name in &names {
            match first.get(&tag_key(name)) {
                Some(target) => merges.push((name.clone(), target.to_string())),
                None => {
                    first.insert(tag_key(name), name);
                }
            }
        }
        // Lowercase acronym plurals ("apis") into their acronym ("API").
        for acronym in names.iter().filter(|n| ends_in_acronym(n)) {
            let plural = format!("{}s", tag_key(acronym));
            for name in names.iter().filter(|n| tag_key(n) == plural) {
                merges.push((name.clone(), acronym.clone()));
            }
        }
        for (alias, tag) in aliases {
            for name in names.iter().filter(|n| tag_key(n) == alias) {
                let target = first.get(&tag_key(tag)).copied().unwrap_or(tag);
                merges.push((name.clone(), target.to_string()));
            }
        }
        if merges.is_empty() {
            return Ok(0);
        }
        let tx = self.write_tx()?;
        let mut n = 0;
        for (old, new) in merges {
            // Gone already when it was merged under another name.
            if rename_in(&tx, &old, Some(&new))?.is_some() {
                n += 1;
            }
        }
        bump_tag_model(&tx)?;
        tx.commit()?;
        Ok(n)
    }

    /// Names of collapsed tags.
    pub fn collapsed_tags(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM tags WHERE collapsed = 1")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_collapsed(&self, tag: &str, collapsed: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE tags SET collapsed = ?2 WHERE name = ?1",
            params![tag, collapsed],
        )?;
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
    /// changes nothing) if another feed already has that URL. The
    /// validators (ETag / Last-Modified) are kept: they were just stored
    /// from the response of the new URL.
    pub fn move_feed(&self, id: i64, url: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE feeds SET url = ?2, \
               title = CASE WHEN title = url THEN ?2 ELSE title END \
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
        Ok(self.insert_new_entries(feed_id, entries)?.len())
    }

    /// Like `insert_entries`, but returns the indexes (into `entries`) of
    /// the entries that were new.
    pub fn insert_new_entries(&mut self, feed_id: i64, entries: &[NewEntry]) -> Result<Vec<usize>> {
        let tx = self.write_tx()?;
        let mut inserted = Vec::new();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO entries \
                   (feed_id, guid, title, link, author, published, content, fetched_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 \
                 WHERE NOT EXISTS \
                   (SELECT 1 FROM deleted_entries WHERE feed_id = ?1 AND guid = ?2) \
                 ON CONFLICT (feed_id, guid) DO NOTHING",
            )?;
            let mut index = tx.prepare(SEARCH_INSERT)?;
            let mut category = tx.prepare(
                "INSERT OR IGNORE INTO entry_categories (entry_id, name) VALUES (?1, ?2)",
            )?;
            let mut term = tx.prepare(INSERT_TERM)?;
            let now = ts(&Utc::now());
            for (i, e) in entries.iter().enumerate() {
                let n = stmt.execute(params![
                    feed_id,
                    e.guid,
                    e.title,
                    e.link,
                    e.author,
                    e.published.as_ref().map(ts),
                    e.content,
                    now,
                ])?;
                if n > 0 {
                    let id = tx.last_insert_rowid();
                    index.execute(params![id, e.title, plain_text(&e.content)])?;
                    for name in e.categories.iter().take(MAX_SUGGESTIONS) {
                        category.execute(params![id, name])?;
                    }
                    // Counted by the fetch worker; here when it wasn't.
                    let counted;
                    let terms = if e.analysis.terms.is_empty() {
                        counted = crate::keywords::terms(&e.title, &e.content);
                        &counted
                    } else {
                        &e.analysis.terms
                    };
                    for (t, n) in terms {
                        term.execute(params![id, t, n])?;
                    }
                    inserted.push(i);
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Document frequencies of `terms`: how many stored entries have each
    /// (absent terms are left out).
    pub fn term_dfs<'a>(
        &self,
        terms: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, u32>> {
        // A few hundred at a time, well under SQLite's variable limit.
        const CHUNK: usize = 400;
        let terms: Vec<&str> = terms.into_iter().collect();
        let mut out = HashMap::new();
        for chunk in terms.chunks(CHUNK) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT term, COUNT(*) FROM entry_terms WHERE term IN ({marks}) GROUP BY term"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
            })?;
            for row in rows {
                let (term, df) = row?;
                out.insert(term, df);
            }
        }
        Ok(out)
    }

    /// Changes whenever the user changes tags (feed tags, accepting or
    /// rejecting entry tags, renaming), so learned profiles can be cached.
    pub fn tag_model_version(&self) -> Result<i64> {
        self.counter(TAG_MODEL_VERSION)
    }

    /// The id of the most recently stored entry (0 when there are none).
    pub fn newest_entry_id(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM entries", [], |r| r.get(0))?)
    }

    /// Examples for learned suggestions: `(tag, terms)` for entries with
    /// each tag, the most recent `per_tag` per tag. Entries count when the
    /// tag was accepted on them, or through their feed if the tag is on at
    /// least two feeds: a tag on one feed only describes that feed's style,
    /// and would just suggest "looks like that feed".
    pub fn training_examples(
        &self,
        per_tag: usize,
    ) -> Result<Vec<(String, crate::keywords::Terms)>> {
        let mut stmt = self.conn.prepare(&format!(
            "WITH examples (tag_id, entry_id) AS ( \
               SELECT ft.tag_id, e.id FROM feed_tags ft JOIN entries e ON e.feed_id = ft.feed_id \
               WHERE ft.tag_id IN \
                 (SELECT tag_id FROM feed_tags GROUP BY tag_id HAVING COUNT(*) >= 2) \
               UNION \
               SELECT tag_id, entry_id FROM entry_tags {BY_USER}), \
             ranked AS ( \
               SELECT t.name AS tag, e.id AS entry_id, ROW_NUMBER() OVER ( \
                 PARTITION BY x.tag_id ORDER BY e.published DESC, e.id DESC) AS n \
               FROM examples x JOIN tags t ON t.id = x.tag_id JOIN entries e ON e.id = x.entry_id) \
             SELECT tag, entry_id FROM ranked WHERE n <= ?1"
        ))?;
        let examples: Vec<(String, i64)> = stmt
            .query_map([i64::try_from(per_tag).unwrap_or(i64::MAX)], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut terms = self.conn.prepare_cached(
            "SELECT term, count FROM entry_terms WHERE entry_id = ?1 ORDER BY term",
        )?;
        examples
            .into_iter()
            .map(|(tag, id)| {
                let t = terms
                    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok((tag, t))
            })
            .collect()
    }

    /// How many entries keyword frequencies are over: all stored ones.
    pub fn keyword_docs(&self) -> Result<u32> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Every term's document frequency, and the number of documents (for
    /// `dear retag`).
    pub fn term_index(&self) -> Result<(HashMap<String, u32>, u32)> {
        let mut stmt = self
            .conn
            .prepare("SELECT term, COUNT(*) FROM entry_terms GROUP BY term")?;
        let df = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((df, self.keyword_docs()?))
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
                "INSERT OR IGNORE INTO deleted_entries (feed_id, guid, deleted_at) \
                 SELECT feed_id, guid, ?2 FROM entries WHERE {OLD_READ}"
            ),
            [&cutoff, &ts(&Utc::now())],
        )?;
        let n = tx.execute(&format!("DELETE FROM entries WHERE {OLD_READ}"), [&cutoff])?;
        // Tags only those entries had.
        prune_tags(&tx)?;
        tx.commit()?;
        Ok(n)
    }

    /// Drop the tombstones of entries deleted from `feed_id` before `cutoff`
    /// that its feed no longer lists (`listed` is every guid it lists now):
    /// they are only there so a refresh doesn't add a deleted entry back.
    /// Returns how many were dropped.
    pub fn forget_deleted(
        &self,
        feed_id: i64,
        listed: &HashSet<&str>,
        cutoff: DateTime<Utc>,
    ) -> Result<usize> {
        // A feed that suddenly lists nothing is more likely broken than
        // empty; keep everything.
        if listed.is_empty() {
            return Ok(0);
        }
        let tx = self.write_tx()?;
        let old: Vec<String> = tx
            .prepare(
                "SELECT guid FROM deleted_entries WHERE feed_id = ?1 \
                 AND (deleted_at IS NULL OR deleted_at < ?2)",
            )?
            .query_map(params![feed_id, ts(&cutoff)], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut n = 0;
        for guid in old.iter().filter(|g| !listed.contains(g.as_str())) {
            n += tx.execute(
                "DELETE FROM deleted_entries WHERE feed_id = ?1 AND guid = ?2",
                params![feed_id, guid],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// One entry, with its content.
    pub fn entry(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self.query_entries("WHERE e.id = ?1", [id], Some(id))?.pop())
    }

    /// Run an entry query (`tail` follows the SELECT), with tags attached.
    /// `single` is a query for one entry: its content is loaded and the tag
    /// lookup limited to it. Lists (`None`) leave `content` empty: they
    /// never show it, and loading it for every row was most of a reload.
    fn query_entries<P: rusqlite::Params>(
        &self,
        tail: &str,
        params: P,
        single: Option<i64>,
    ) -> Result<Vec<Entry>> {
        let content = if single.is_some() { "e.content" } else { "''" };
        let select = ENTRY_SELECT.replace("{content}", content);
        let mut stmt = self.conn.prepare(&format!("{select} {tail}"))?;
        let rows = stmt.query_map(params, entry_from_row)?;
        let mut entries: Vec<Entry> = rows.collect::<rusqlite::Result<_>>()?;
        self.attach_entry_tags(&mut entries, single)?;
        Ok(entries)
    }

    fn attach_entry_tags(&self, entries: &mut [Entry], only: Option<i64>) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "SELECT et.entry_id, t.name, et.state FROM entry_tags et \
             JOIN tags t ON t.id = et.tag_id \
             WHERE et.state != 'rejected' AND (?1 IS NULL OR et.entry_id = ?1) \
             ORDER BY t.name COLLATE NOCASE",
        )?;
        let mut by_entry: HashMap<i64, (Vec<String>, Vec<String>)> = HashMap::new();
        for row in stmt.query_map([only], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, name, state) = row?;
            let slot = by_entry.entry(id).or_default();
            match TagState::from_db(&state) {
                TagState::Accepted | TagState::Auto => slot.0.push(name),
                _ => slot.1.push(name),
            }
        }
        for e in entries {
            if let Some((tags, suggested)) = by_entry.remove(&e.id) {
                e.tags = tags;
                e.suggested = suggested;
            }
        }
        Ok(())
    }

    pub fn entries_for_feed(&self, feed_id: i64) -> Result<Vec<Entry>> {
        self.query_entries(
            "WHERE e.feed_id = ?1 ORDER BY e.published DESC, e.id DESC",
            [feed_id],
            None,
        )
    }

    /// The dashboard: every entry not archived, read or not.
    pub fn inbox_entries(&self) -> Result<Vec<Entry>> {
        self.query_entries(
            "WHERE e.archived = 0 ORDER BY e.published DESC, e.id DESC",
            [],
            None,
        )
    }

    pub fn unread_entries(&self) -> Result<Vec<Entry>> {
        self.query_entries(
            "WHERE e.read = 0 ORDER BY e.published DESC, e.id DESC",
            [],
            None,
        )
    }

    /// Entries with tag `tag`: those of its feeds plus those tagged directly.
    pub fn entries_for_tag(&self, tag: &str) -> Result<Vec<Entry>> {
        self.query_entries(
            &format!(
                "WHERE e.feed_id IN ({FEEDS_WITH_TAG}) OR e.id IN ({ENTRIES_WITH_TAG}) \
                 ORDER BY e.published DESC, e.id DESC"
            ),
            [tag],
            None,
        )
    }

    pub fn starred_entries(&self) -> Result<Vec<Entry>> {
        self.query_entries(
            "WHERE e.starred = 1 ORDER BY e.published DESC, e.id DESC",
            [],
            None,
        )
    }

    pub fn set_starred(&self, entry_id: i64, starred: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE entries SET starred = ?2 WHERE id = ?1",
            params![entry_id, starred],
        )?;
        Ok(())
    }

    /// Full-text search over titles and content (see [`fts_query`] for the
    /// syntax), best matches first (title matches weigh more), at most 500.
    /// When that finds nothing, falls back to a plain substring search, which
    /// covers what whole-word search can't: text without spaces (Chinese,
    /// Japanese) and fragments inside words ("script" in "JavaScript").
    pub fn search_entries(&self, query: &str) -> Result<Vec<Entry>> {
        if let Some(fts) = fts_query(query) {
            let found = self.query_entries(
                "JOIN entries_fts ON entries_fts.rowid = e.id WHERE entries_fts MATCH ?1 \
                 ORDER BY bm25(entries_fts, 5.0, 1.0), e.published DESC, e.id DESC LIMIT 500",
                [fts],
                None,
            )?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        self.search_substring(query.trim())
    }

    /// Entries whose title or content contains `query` (ASCII
    /// case-insensitive; `%` and `_` are literal), newest first, at most 500.
    /// Slower than FTS, and it sees the HTML, so it's only a fallback.
    fn search_substring(&self, query: &str) -> Result<Vec<Entry>> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        self.query_entries(
            "WHERE e.title LIKE ?1 ESCAPE '\\' OR e.content LIKE ?1 ESCAPE '\\' \
             ORDER BY e.published DESC, e.id DESC LIMIT 500",
            [format!("%{escaped}%")],
            None,
        )
    }

    /// Mark an entry read or unread. Marking it unread also un-archives it,
    /// so it is back on the dashboard.
    pub fn set_read(&self, entry_id: i64, read: bool) -> Result<()> {
        let tx = self.write_tx()?;
        set_read_in(&tx, &[entry_id], read)?;
        tx.commit()?;
        Ok(())
    }

    /// Mark entries read, returning how many were unread.
    pub fn mark_read(&self, entry_ids: &[i64]) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = set_read_in(&tx, entry_ids, true)?;
        tx.commit()?;
        Ok(n)
    }

    /// Archive (which also marks read) or un-archive entries.
    pub fn set_archived(&self, entry_ids: &[i64], archived: bool) -> Result<()> {
        let tx = self.write_tx()?;
        if archived {
            set_read_in(&tx, entry_ids, true)?;
        }
        for &id in entry_ids {
            tx.execute(
                "UPDATE entries SET archived = ?2 WHERE id = ?1",
                params![id, archived],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_feed_read(&self, feed_id: i64) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE entries SET read = 1 WHERE feed_id = ?1 AND read = 0",
            [feed_id],
        )?;
        bump_counter(&tx, LIFETIME_READ, n)?;
        tx.commit()?;
        Ok(n)
    }

    pub fn mark_tag_read(&self, tag: &str) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            &format!(
                "UPDATE entries SET read = 1 WHERE read = 0 \
                 AND (feed_id IN ({FEEDS_WITH_TAG}) OR id IN ({ENTRIES_WITH_TAG}))"
            ),
            [tag],
        )?;
        bump_counter(&tx, LIFETIME_READ, n)?;
        tx.commit()?;
        Ok(n)
    }

    // ---- counters / stats ------------------------------------------------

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
    fn full_text_search() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let new = |guid: &str, title: &str, content: &str| NewEntry {
            title: title.into(),
            content: content.into(),
            ..entry(guid)
        };
        db.insert_entries(
            f.id,
            &[
                new("a", "Rust 2026", "<p>An update.</p>"),
                new(
                    "b",
                    "Notes",
                    r#"<p>About <a href="/x">running</a> Rust async code, 100% of cases.</p>"#,
                ),
                new("c", "Café culture", "<p>espresso and more</p>"),
            ],
        )
        .unwrap();
        let found = |q: &str| -> Vec<String> {
            db.search_entries(q)
                .unwrap()
                .into_iter()
                .map(|e| e.guid)
                .collect()
        };
        assert_eq!(found("rust"), vec!["a", "b"], "title matches rank first");
        assert_eq!(found("RUST async"), vec!["b"], "all words must match");
        assert_eq!(found("run"), vec!["b"], "stemming: running");
        assert_eq!(found("asyn*"), vec!["b"], "prefix");
        assert_eq!(found("\"async code\""), vec!["b"], "phrase");
        assert!(found("\"code async\"").is_empty());
        assert_eq!(found("cafe"), vec!["c"], "accents folded");
        // Markup isn't in the index; only the substring fallback (which runs
        // when the text has no match) sees it. That's the known trade-off.
        let fts_only = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM entries_fts WHERE entries_fts MATCH '\"href\"'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(fts_only, 0, "markup isn't indexed");
        assert_eq!(found("href"), vec!["b"], "fallback sees the HTML");
        assert_eq!(found("100%"), vec!["b"]);
        // FTS syntax in the query is just text, not an error.
        for odd in [
            "AND", "NOT rust", "a OR b", "(", "\"", "col:rust", "-", "*", "  ",
        ] {
            db.search_entries(odd).unwrap();
        }
        assert_eq!(found("%"), vec!["b"], "fallback: % is literal (\"100%\")");
        assert!(
            found("_").is_empty(),
            "fallback: _ is literal, not a wildcard"
        );

        // Deleted entries (cleanup, or a deleted feed) leave the index.
        db.delete_feed(f.id).unwrap();
        assert!(found("rust").is_empty());
        let rows: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM entries_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn search_falls_back_to_substrings() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let mut zh = entry("zh");
        zh.title = "我喜欢学习编程语言".into();
        let mut js = entry("js");
        js.content = "<p>Modern JavaScript tips</p>".into();
        db.insert_entries(f.id, &[zh, js]).unwrap();
        let found = |q: &str| -> Vec<String> {
            db.search_entries(q)
                .unwrap()
                .into_iter()
                .map(|e| e.guid)
                .collect()
        };
        assert_eq!(found("编程"), vec!["zh"], "no spaces between words");
        assert_eq!(found("script"), vec!["js"], "inside a word");
        assert!(found("nothing-like-this").is_empty());
        assert!(found("   ").is_empty());
    }

    #[test]
    fn missing_entries_are_indexed_on_every_open() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(f.id, &[entry("1")]).unwrap();
        // As if an older dear (without search) inserted one.
        db.conn
            .execute(
                "INSERT INTO entries (feed_id, guid, title, content, fetched_at) \
                 VALUES (?1, 'late', 'Late zebra', '', '')",
                [f.id],
            )
            .unwrap();
        db.index_for_search().unwrap();
        assert_eq!(db.search_entries("zebra").unwrap()[0].guid, "late");
        let rows: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM entries_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2, "each entry once");
    }

    #[test]
    fn deleting_entries_updates_keyword_counts() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        let doc = |g: &str| NewEntry {
            title: "zebra".into(),
            ..entry(g)
        };
        db.insert_entries(a.id, &[doc("a1"), doc("a2")]).unwrap();
        db.insert_entries(b.id, &[doc("b1")]).unwrap();
        let (df, docs) = db.term_index().unwrap();
        assert_eq!((df["zebra"], docs), (3, 3), "counted as they're stored");
        db.delete_feed(a.id).unwrap();
        assert_eq!(db.term_dfs(["zebra"]).unwrap()["zebra"], 1);
        assert_eq!(db.keyword_docs().unwrap(), 1);
        db.delete_feed(b.id).unwrap();
        assert!(
            db.term_dfs(["zebra"]).unwrap().is_empty(),
            "gone with their entries"
        );
        assert_eq!(db.keyword_docs().unwrap(), 0);
    }

    #[test]
    fn many_terms_are_looked_up_in_chunks() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let words: Vec<String> = (0..1000).map(|i| format!("word{i:04}")).collect();
        let body = words.join(" ");
        db.insert_entries(
            f.id,
            &[NewEntry {
                guid: "1".into(),
                title: "t".into(),
                content: body,
                ..Default::default()
            }],
        )
        .unwrap();
        let stored: Vec<String> = db
            .conn
            .prepare("SELECT term FROM entry_terms")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(stored.len(), crate::keywords::MAX_TERMS);
        // More than one chunk's worth, including some no entry has.
        let missing: Vec<String> = (0..200).map(|i| format!("missing{i}")).collect();
        let asked: Vec<&str> = stored.iter().chain(&missing).map(String::as_str).collect();
        assert!(asked.len() > 400);
        let df = db.term_dfs(asked.iter().copied()).unwrap();
        assert_eq!(df.len(), stored.len());
        assert!(df.values().all(|&n| n == 1));
    }

    #[test]
    fn query_syntax() {
        assert_eq!(
            fts_query("rust  async").as_deref(),
            Some("\"rust\" \"async\"")
        );
        assert_eq!(
            fts_query("tok* \"a b\"").as_deref(),
            Some("\"tok\"* \"a b\"")
        );
        assert_eq!(fts_query("say\"hi").as_deref(), Some("\"say\"\"hi\""));
        assert_eq!(
            fts_query("\"unclosed phrase").as_deref(),
            Some("\"unclosed phrase\"")
        );
        assert_eq!(fts_query(" - * % "), None);
    }

    #[test]
    fn existing_entries_are_indexed_on_upgrade() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..12] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 12).unwrap();
        conn.execute(
            "INSERT INTO feeds (id, url, title, created_at) VALUES (1, 'u', 't', '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries (feed_id, guid, title, content, fetched_at) \
             VALUES (1, 'g', 'Old post', '<p>about <b>zebras</b></p>', '')",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        assert_eq!(db.search_entries("zebra").unwrap().len(), 1);
        // Only once: reopening doesn't index twice.
        db.index_for_search().unwrap();
        let rows: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM entries_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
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

    fn tags_of(db: &Db, id: i64) -> Vec<String> {
        db.feed(id).unwrap().unwrap().tags
    }

    #[test]
    fn feed_tags() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        let tags = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        db.set_feed_tags(a.id, &tags(&[" #Tech ", "rust", "RUST", " "]))
            .unwrap();
        db.set_feed_tags(b.id, &tags(&["tech", "News"])).unwrap();
        assert_eq!(
            tags_of(&db, a.id),
            vec!["rust", "Tech"],
            "tidied, case-insensitive, sorted"
        );
        assert_eq!(
            tags_of(&db, b.id),
            vec!["News", "Tech"],
            "one Tech tag, first spelling wins"
        );

        db.insert_entries(a.id, &[entry("1"), entry("2")]).unwrap();
        db.insert_entries(b.id, &[entry("3")]).unwrap();
        assert_eq!(db.entries_for_tag("TECH").unwrap().len(), 3);
        assert_eq!(db.entries_for_tag("rust").unwrap().len(), 2);
        assert_eq!(db.mark_tag_read("rust").unwrap(), 2);
        let s = db.stats().unwrap();
        assert_eq!((s.unread, s.lifetime_read), (1, 2));

        // Replacing tags drops the ones no feed uses.
        db.set_feed_tags(a.id, &tags(&["Tech"])).unwrap();
        assert!(db.entries_for_tag("rust").unwrap().is_empty());
        assert_eq!(db.rename_tag("rust", Some("x")).unwrap(), 0, "gone");
    }

    #[test]
    fn merging_tags_into_one() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        db.set_feed_tags(a.id, &["ML".into(), "AI".into()]).unwrap();
        db.set_feed_tags(b.id, &["Machine Learning".into()])
            .unwrap();
        let sources = vec!["ML".to_string(), "Machine Learning".into(), "AI".into()];
        assert_eq!(db.merge_tags_into(&sources, "AI").unwrap(), 2);
        assert_eq!(tags_of(&db, a.id), vec!["AI"]);
        assert_eq!(tags_of(&db, b.id), vec!["AI"]);
        assert_eq!(db.tag_names().unwrap(), vec!["AI"]);
        assert_eq!(db.merge_tags_into(&sources, "AI").unwrap(), 0, "gone");
    }

    #[test]
    fn renaming_tags() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        db.set_feed_tags(a.id, &["Tech".into(), "News".into()])
            .unwrap();
        db.set_feed_tags(b.id, &["News".into()]).unwrap();
        db.set_collapsed("Tech", true).unwrap();

        assert_eq!(db.rename_tag("tech", Some("Rust")).unwrap(), 1);
        assert_eq!(tags_of(&db, a.id), vec!["News", "Rust"]);
        assert!(
            db.collapsed_tags().unwrap().contains("Rust"),
            "collapse carries over"
        );

        assert_eq!(db.rename_tag("Rust", Some("news")).unwrap(), 1, "merge");
        assert_eq!(tags_of(&db, a.id), vec!["News"]);
        assert!(
            db.collapsed_tags().unwrap().is_empty(),
            "merged into News's state"
        );

        db.rename_tag("News", Some("NEWS")).unwrap();
        assert_eq!(tags_of(&db, b.id), vec!["NEWS"], "case change");

        assert_eq!(
            db.rename_tag("news", Some("  ")).unwrap(),
            2,
            "blank removes"
        );
        assert!(tags_of(&db, a.id).is_empty() && tags_of(&db, b.id).is_empty());
        assert!(
            db.tag_names().unwrap().is_empty(),
            "nothing else refers to it"
        );
    }

    #[test]
    fn removing_a_tag_rejects_it_and_keeps_its_mute() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 3);
        db.set_feed_tags(f.id, &["misc".into()]).unwrap();
        let (g, more) = feed_with_entries(&mut db, "v", 1);
        let cat = |tag: &str| vec![suggestion(tag, TagSource::Category, false)];
        db.suggest_tags(g.id, &[("0", cat("misc"))]).unwrap();
        db.set_entry_tag(ids[0], "other", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_tag_muted("misc", true).unwrap();
        assert_eq!(db.rename_tag("misc", None).unwrap(), 1);
        assert!(tags_of(&db, f.id).is_empty());
        assert_eq!(states(&db, more[0]), vec![("misc".into(), "rejected")]);
        // A refresh suggesting it again doesn't bring it back.
        db.suggest_tags(g.id, &[("0", cat("misc"))]).unwrap();
        assert_eq!(states(&db, more[0]), vec![("misc".into(), "rejected")]);
        let info = db.tag_list().unwrap();
        assert!(
            info.iter().any(|t| t.summary.name == "misc" && t.muted),
            "{info:?}"
        );
        assert_eq!(
            states(&db, ids[0]),
            vec![("other".into(), "accepted")],
            "others untouched"
        );
    }

    #[test]
    fn merging_keeps_the_stronger_decision_and_the_mute() {
        let mut db = Db::open_in_memory().unwrap();
        let (_, ids) = feed_with_entries(&mut db, "u", 4);
        let set = |id, tag, state| {
            db.set_entry_tag(id, tag, state, TagSource::Category)
                .unwrap();
        };
        set(ids[0], "js", TagState::Accepted);
        set(ids[0], "JavaScript", TagState::Suggested);
        set(ids[1], "js", TagState::Rejected);
        set(ids[1], "JavaScript", TagState::Auto);
        set(ids[2], "js", TagState::Suggested);
        set(ids[2], "JavaScript", TagState::Auto);
        set(ids[3], "js", TagState::Accepted);
        set(ids[3], "JavaScript", TagState::Rejected); // a tie: the target's
        db.set_tag_muted("js", true).unwrap();
        db.rename_tag("js", Some("JavaScript")).unwrap();
        let got: Vec<_> = ids.iter().map(|&id| states(&db, id)).collect();
        assert_eq!(
            got,
            vec![
                vec![("JavaScript".into(), "accepted")],
                vec![("JavaScript".into(), "rejected")],
                vec![("JavaScript".into(), "auto")],
                vec![("JavaScript".into(), "rejected")],
            ]
        );
        assert!(
            db.tag_list().unwrap().iter().all(|t| t.muted),
            "mute carried over"
        );
    }

    #[test]
    fn retag_judges_tags_on_their_full_history() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 30);
        let guids: Vec<String> = (0..30).map(|i| i.to_string()).collect();
        let misc = vec![suggestion("misc", TagSource::Category, false)];
        for g in &guids {
            db.suggest_tags(f.id, &[(g.as_str(), misc.clone())])
                .unwrap();
        }
        // The user removed it from 5 of 30: mostly kept.
        for &id in &ids[..5] {
            db.set_entry_tag(id, "misc", TagState::Rejected, TagSource::User)
                .unwrap();
        }
        db.retag(|_, _| misc.clone()).unwrap();
        let auto = ids[5..]
            .iter()
            .filter(|&&id| states(&db, id) == vec![("misc".to_string(), "auto")])
            .count();
        assert_eq!(auto, 25, "still applied everywhere it was");
        assert_eq!(states(&db, ids[0]), vec![("misc".into(), "rejected")]);
    }

    #[test]
    fn retag_keeps_what_the_users_tags_imply_and_stored_categories() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(
            f.id,
            &[NewEntry {
                guid: "1".into(),
                title: "t".into(),
                categories: vec!["Gaming".into()],
                ..Default::default()
            }],
        )
        .unwrap();
        let id = db.entry_id(f.id, "1").unwrap().unwrap();
        db.set_entry_tag(id, "tokio", TagState::Accepted, TagSource::User)
            .unwrap();
        db.suggest_entry_tags(id, f.id, &[suggestion("rust", TagSource::Implied, false)])
            .unwrap();
        // What retag's tagger would return: implications of the user's tags,
        // and categories (when on) from what was stored with the entry.
        let retag = |categories_on: bool| {
            db.retag(|s, _| {
                let mut out: Vec<Suggestion> = Vec::new();
                if s.tags.contains(&"tokio".to_string()) {
                    out.push(suggestion("rust", TagSource::Implied, false));
                }
                if categories_on {
                    out.extend(
                        s.categories
                            .iter()
                            .map(|c| suggestion(c, TagSource::Category, false)),
                    );
                }
                out
            })
            .unwrap()
        };
        retag(false);
        assert_eq!(
            states(&db, id),
            vec![("rust".into(), "auto"), ("tokio".into(), "accepted")],
            "categories off: the category tag goes, the implied one stays"
        );
        retag(true);
        assert_eq!(
            states(&db, id),
            vec![
                ("Gaming".into(), "auto"),
                ("rust".into(), "auto"),
                ("tokio".into(), "accepted")
            ],
            "categories back on: restored from the entry's own"
        );
    }

    #[test]
    fn tag_list_tells_apart_non_ascii_case() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 1);
        db.set_feed_tags(f.id, &["Ärger".into()]).unwrap();
        db.set_entry_tag(ids[0], "ärger", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_tag_muted("ärger", true).unwrap();
        let tags = db.tag_list().unwrap();
        let get = |name: &str| tags.iter().find(|t| t.summary.name == name).unwrap();
        assert_eq!((get("Ärger").feeds, get("Ärger").muted), (1, false));
        assert_eq!((get("ärger").feeds, get("ärger").muted), (0, true));
    }

    fn suggestion(tag: &str, source: TagSource, accept: bool) -> Suggestion {
        Suggestion {
            tag: tag.into(),
            source,
            accept,
        }
    }

    fn states(db: &Db, entry_id: i64) -> Vec<(String, &'static str)> {
        db.entry_tags(entry_id)
            .unwrap()
            .into_iter()
            .map(|t| (t.tag, t.state.as_str()))
            .collect()
    }

    #[test]
    fn entry_tag_suggestions_and_decisions() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.set_feed_tags(f.id, &["Tech".into()]).unwrap();
        db.insert_entries(f.id, &[entry("1")]).unwrap();
        let id = db.entries_for_feed(f.id).unwrap()[0].id;

        let first = vec![
            suggestion("rust", TagSource::Category, false),
            suggestion("tech", TagSource::Category, false), // the feed already has it
            suggestion("news", TagSource::Rule, true),
            suggestion("zebra", TagSource::Keyword, false), // a word no tag uses
        ];
        db.suggest_tags(
            f.id,
            &[
                ("1", first),
                ("missing", vec![suggestion("x", TagSource::Rule, false)]),
            ],
        )
        .unwrap();
        assert_eq!(
            states(&db, id),
            vec![
                ("news".into(), "accepted"),
                ("rust".into(), "auto"),
                ("zebra".into(), "suggested")
            ]
        );
        let e = db.entry(id).unwrap().unwrap();
        assert_eq!(
            (e.tags, e.suggested),
            (
                vec!["news".to_string(), "rust".to_string()],
                vec!["zebra".to_string()]
            )
        );

        // Decisions stick: a later suggestion doesn't undo a rejection, and
        // an accept rule only upgrades pending suggestions.
        db.set_entry_tag(id, "rust", TagState::Rejected, TagSource::User)
            .unwrap();
        db.set_entry_tag(id, "news", TagState::Rejected, TagSource::User)
            .unwrap();
        db.set_entry_tag(id, "zebra", TagState::Rejected, TagSource::User)
            .unwrap();
        db.suggest_tags(
            f.id,
            &[(
                "1",
                vec![
                    suggestion("rust", TagSource::Rule, true),
                    suggestion("news", TagSource::Category, false),
                ],
            )],
        )
        .unwrap();
        assert_eq!(
            states(&db, id),
            vec![
                ("news".into(), "rejected"),
                ("rust".into(), "rejected"),
                ("zebra".into(), "rejected")
            ]
        );
        let e = db.entry(id).unwrap().unwrap();
        assert!(
            e.tags.is_empty() && e.suggested.is_empty(),
            "rejected tags are hidden"
        );

        // Tags move up: suggested, auto, accepted.
        let suggest = |s: Suggestion| db.suggest_tags(f.id, &[("1", vec![s])]).unwrap();
        suggest(suggestion("async", TagSource::Keyword, false));
        assert!(states(&db, id).contains(&("async".into(), "suggested")));
        suggest(suggestion("async", TagSource::Category, false));
        assert!(states(&db, id).contains(&("async".into(), "auto")));
        suggest(suggestion("async", TagSource::Keyword, false));
        assert!(
            states(&db, id).contains(&("async".into(), "auto")),
            "never down"
        );
        suggest(suggestion("async", TagSource::Rule, true));
        assert!(
            states(&db, id).contains(&("async".into(), "accepted")),
            "accept rule upgrades"
        );

        // Rejected-only tags survive pruning, so the rejection is remembered.
        db.set_feed_tags(f.id, &[]).unwrap();
        assert!(db.entry_tags(id).unwrap().iter().any(|t| t.tag == "rust"));
    }

    /// A feed with `n` entries ("0", "1", ...) and their ids.
    fn feed_with_entries(db: &mut Db, url: &str, n: usize) -> (Feed, Vec<i64>) {
        let f = db.add_feed(url, "t").unwrap();
        let guids: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        let entries: Vec<NewEntry> = guids.iter().map(|g| entry(g)).collect();
        db.insert_entries(f.id, &entries).unwrap();
        let ids = guids
            .iter()
            .map(|g| db.entry_id(f.id, g).unwrap().unwrap())
            .collect();
        (f, ids)
    }

    #[test]
    fn keywords_are_applied_only_for_tags_in_use() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 3);
        let kw = |tag: &str| vec![suggestion(tag, TagSource::Keyword, false)];
        db.suggest_tags(f.id, &[("0", kw("tokio"))]).unwrap();
        assert_eq!(states(&db, ids[0]), vec![("tokio".into(), "suggested")]);
        // A suggestion alone doesn't make the tag "in use"...
        db.suggest_tags(f.id, &[("1", kw("tokio"))]).unwrap();
        assert_eq!(states(&db, ids[1]), vec![("tokio".into(), "suggested")]);
        // ...but tagging an entry with it does.
        db.set_entry_tag(ids[0], "tokio", TagState::Accepted, TagSource::User)
            .unwrap();
        db.suggest_tags(f.id, &[("2", kw("tokio"))]).unwrap();
        assert_eq!(states(&db, ids[2]), vec![("tokio".into(), "auto")]);
        // So does a feed having it.
        let (g, other) = feed_with_entries(&mut db, "v", 1);
        db.set_feed_tags(f.id, &["Async".into()]).unwrap();
        db.suggest_tags(g.id, &[("0", kw("async"))]).unwrap();
        assert_eq!(states(&db, other[0]), vec![("Async".into(), "auto")]);
    }

    #[test]
    fn tags_the_user_keeps_removing_are_only_suggested() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 8);
        let (g, other) = feed_with_entries(&mut db, "v", 1);
        let cat = |tag: &str| vec![suggestion(tag, TagSource::Category, false)];
        let guids: Vec<String> = (0..8).map(|i| i.to_string()).collect();
        for g in &guids[..5] {
            db.suggest_tags(f.id, &[(g.as_str(), cat("misc"))]).unwrap();
        }
        // Removing 3 of 5 is more than half.
        for &id in &ids[..3] {
            db.set_entry_tag(id, "misc", TagState::Rejected, TagSource::User)
                .unwrap();
        }
        db.suggest_tags(f.id, &[("5", cat("misc"))]).unwrap();
        assert_eq!(states(&db, ids[5]), vec![("misc".into(), "suggested")]);
        // Other feeds go by the tag's overall record when they have none.
        db.suggest_tags(g.id, &[("0", cat("misc"))]).unwrap();
        assert_eq!(states(&db, other[0]), vec![("misc".into(), "suggested")]);
        let info = db.tag_list().unwrap();
        let misc = info.iter().find(|t| t.summary.name == "misc").unwrap();
        assert_eq!(
            misc.auto,
            AutoStats {
                applied: 5,
                removed: 3
            }
        );
        assert!(misc.auto.demoted());

        // Accepting suggestions counts in its favor again (3 of 7 removed).
        db.set_entry_tag(ids[5], "misc", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(other[0], "misc", TagState::Accepted, TagSource::User)
            .unwrap();
        db.suggest_tags(f.id, &[("6", cat("misc"))]).unwrap();
        assert_eq!(states(&db, ids[6]), vec![("misc".into(), "auto")]);

        // Tags the user added themselves don't count either way.
        db.set_entry_tag(ids[7], "mine", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(ids[7], "mine", TagState::Rejected, TagSource::User)
            .unwrap();
        let mine = db.tag_list().unwrap();
        assert!(mine.iter().all(|t| t.summary.name != "mine"), "{mine:?}");
    }

    #[test]
    fn muted_tags_are_only_suggested() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 2);
        let cat = vec![suggestion("misc", TagSource::Category, false)];
        db.suggest_tags(f.id, &[("0", cat.clone())]).unwrap();
        assert_eq!(states(&db, ids[0]), vec![("misc".into(), "auto")]);

        assert_eq!(db.set_tag_muted("MISC", true).unwrap(), 1);
        assert_eq!(states(&db, ids[0]), vec![("misc".into(), "suggested")]);
        db.suggest_tags(f.id, &[("1", cat.clone())]).unwrap();
        assert_eq!(states(&db, ids[1]), vec![("misc".into(), "suggested")]);
        // Listed (so it can be unmuted) and kept even when nothing uses it.
        db.set_entry_tag(ids[0], "misc", TagState::Rejected, TagSource::User)
            .unwrap();
        db.delete_feed(f.id).unwrap();
        let tags = db.tag_list().unwrap();
        assert_eq!(tags.len(), 1);
        assert!(tags[0].muted);

        db.set_tag_muted("misc", false).unwrap();
        assert!(db.tag_list().unwrap().is_empty(), "pruned once unmuted");
        assert_eq!(db.set_tag_muted("nope", true).unwrap(), 0);
    }

    #[test]
    fn spellings_of_a_tag_are_one_tag() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 2);
        db.set_feed_tags(f.id, &["Machine Learning".into()])
            .unwrap();
        db.set_entry_tag(
            ids[0],
            "machine-learning",
            TagState::Accepted,
            TagSource::User,
        )
        .unwrap();
        db.suggest_tags(
            f.id,
            &[(
                "1",
                vec![suggestion("machine_learning", TagSource::Category, false)],
            )],
        )
        .unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["Machine Learning"]);
        assert!(
            db.entry_tags(ids[1]).unwrap().is_empty(),
            "the feed has it already"
        );

        // Renaming onto another spelling of a tag merges into it.
        let (g, _) = feed_with_entries(&mut db, "v", 1);
        db.set_feed_tags(g.id, &["ml".into()]).unwrap();
        db.rename_tag("ml", Some("MACHINE-learning")).unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["Machine Learning"]);
        assert_eq!(tags_of(&db, g.id), vec!["Machine Learning"]);
        // Renaming a tag to another spelling of itself just respells it.
        db.rename_tag("Machine Learning", Some("machine-learning"))
            .unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["machine-learning"]);
    }

    #[test]
    fn plurals_are_one_tag() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 2);
        db.set_feed_tags(f.id, &["Video Games".into()]).unwrap();
        db.set_entry_tag(ids[0], "union", TagState::Accepted, TagSource::User)
            .unwrap();
        db.suggest_tags(
            f.id,
            &[("1", vec![suggestion("Unions", TagSource::Category, false)])],
        )
        .unwrap();
        db.set_entry_tag(ids[1], "video game", TagState::Accepted, TagSource::User)
            .unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["Video Games", "union"]);
        assert_eq!(
            states(&db, ids[1]),
            vec![("union".into(), "auto"), ("Video Games".into(), "accepted")]
        );
        // "news" isn't the plural of "new".
        db.set_entry_tag(ids[0], "new", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(ids[0], "news", TagState::Accepted, TagSource::User)
            .unwrap();
        assert_eq!(db.tag_names().unwrap().len(), 4);
    }

    #[test]
    fn lowercase_acronym_plurals_join_the_acronym() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 3);
        // "apis" first: with no "API" yet it's a tag of its own...
        db.set_entry_tag(ids[0], "apis", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(ids[1], "analysis", TagState::Accepted, TagSource::User)
            .unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["apis", "analysis"]);
        // ...until "API" comes along and takes it over, entries and all.
        db.set_feed_tags(f.id, &["API".into()]).unwrap();
        assert_eq!(db.tag_names().unwrap(), vec!["API", "analysis"]);
        assert_eq!(states(&db, ids[0]), vec![("API".into(), "accepted")]);
        // Later spellings land on it, in any case.
        for name in ["Apis", "apis", "API"] {
            db.set_entry_tag(ids[2], name, TagState::Accepted, TagSource::User)
                .unwrap();
        }
        assert_eq!(states(&db, ids[2]), vec![("API".into(), "accepted")]);
        db.set_entry_tag(ids[2], "rest apis", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(ids[2], "REST API", TagState::Accepted, TagSource::User)
            .unwrap();
        assert_eq!(
            states(&db, ids[2]),
            vec![("API".into(), "accepted"), ("REST API".into(), "accepted")]
        );
        // Only onto an acronym: "news" doesn't join "new".
        db.set_entry_tag(ids[2], "new", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(ids[2], "news", TagState::Accepted, TagSource::User)
            .unwrap();
        assert_eq!(states(&db, ids[2]).len(), 4);
    }

    #[test]
    fn stored_lowercase_acronym_plurals_are_merged() {
        let db = Db::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                "INSERT INTO tags (name, key) VALUES ('apis', 'apis'), ('API', 'api'), \
                 ('new', 'new'), ('news', 'news');",
            )
            .unwrap();
        assert_eq!(db.merge_tags([]).unwrap(), 1);
        assert_eq!(db.tag_names().unwrap(), vec!["API", "new", "news"]);
    }

    #[test]
    fn tag_keys_are_filled_in_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dear.db");
        {
            let db = Db::open(&path).unwrap();
            // As an older dear (or a migration) would leave them.
            db.conn
                .execute_batch(
                    "INSERT INTO tags (name) VALUES ('Union'), ('unions'), ('Data Centers'); \
                     INSERT INTO tags (name, key) VALUES ('data center', 'stale');",
                )
                .unwrap();
            db.conn
                .execute("DELETE FROM counters WHERE name = ?1", [TAG_KEYS])
                .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let keys: Vec<(String, String)> = db
            .conn
            .prepare("SELECT name, key FROM tags ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            keys,
            vec![
                ("Union".into(), "union".into()),
                ("unions".into(), "union".into()),
                ("Data Centers".into(), "data center".into()),
                ("data center".into(), "data center".into()),
            ]
        );
        assert_eq!(db.merge_tags([]).unwrap(), 2);
        assert_eq!(db.tag_names().unwrap(), vec!["Union", "Data Centers"]);
    }

    #[test]
    fn merging_old_spellings_and_aliases() {
        let db = Db::open_in_memory().unwrap();
        // Stored before tags were looked up by key (as an upgrade would find).
        db.conn
            .execute_batch(
                "INSERT INTO tags (name) VALUES ('Machine Learning'), ('machine-learning'), \
                 ('js'), ('JavaScript'), ('rustlang');",
            )
            .unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.conn
            .execute(
                "INSERT INTO feed_tags (feed_id, tag_id) SELECT ?1, id FROM tags \
                 WHERE name != 'JavaScript'",
                [f.id],
            )
            .unwrap();
        let n = db
            .merge_tags([("js", "javascript"), ("rustlang", "rust")])
            .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            tags_of(&db, f.id),
            vec!["JavaScript", "Machine Learning", "rust"]
        );
        assert_eq!(
            db.merge_tags([("js", "javascript")]).unwrap(),
            0,
            "idempotent"
        );
    }

    #[test]
    fn tags_in_use_leave_out_suggestions() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 1);
        db.set_feed_tags(f.id, &["feed".into()]).unwrap();
        for (tag, state) in [
            ("kept", TagState::Accepted),
            ("auto", TagState::Auto),
            ("maybe", TagState::Suggested),
            ("no", TagState::Rejected),
        ] {
            db.set_entry_tag(ids[0], tag, state, TagSource::Keyword)
                .unwrap();
        }
        assert_eq!(db.tags_in_use().unwrap(), vec!["feed", "kept", "auto"]);
        assert_eq!(db.tag_names().unwrap().len(), 5);
    }

    #[test]
    fn boilerplate_is_common_within_a_feed() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        let entries: Vec<NewEntry> = (0..10)
            .map(|i| NewEntry {
                guid: i.to_string(),
                title: format!("Post {i}"),
                content: if i < 5 {
                    "<p>Thanks to our sponsor Acme Widgets</p>".into()
                } else {
                    format!("<p>about widgets {i}</p>")
                },
                ..Default::default()
            })
            .collect();
        db.insert_entries(f.id, &entries[..9]).unwrap();
        assert!(
            !db.is_boilerplate(f.id, "Acme Widgets").unwrap(),
            "too few entries"
        );
        db.insert_entries(f.id, &entries[9..]).unwrap();
        assert!(db.is_boilerplate(f.id, "Acme Widgets").unwrap(), "5 of 10");
        assert!(
            db.is_boilerplate(f.id, "widget").unwrap(),
            "stemmed like search"
        );
        assert!(
            !db.is_boilerplate(f.id, "sponsor acme widgets thanks")
                .unwrap(),
            "a phrase"
        );
        assert!(!db.is_boilerplate(f.id, "\"*").unwrap());
        let g = db.add_feed("v", "t").unwrap();
        assert!(!db.is_boilerplate(g.id, "Acme").unwrap(), "per feed");
    }

    #[test]
    fn keyword_counts_are_redone_when_terms_change() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(
            f.id,
            &[NewEntry {
                guid: "1".into(),
                title: "Runtimes".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        // Counted by an older dear, which didn't stem.
        db.conn
            .execute("UPDATE entry_terms SET term = 'runtimes'", [])
            .unwrap();
        db.conn
            .execute("DELETE FROM counters WHERE name = ?1", [TERMS_VERSION])
            .unwrap();
        db.recount_terms().unwrap();
        assert!(db.term_dfs(["runtimes"]).unwrap().is_empty());
        assert_eq!(db.term_dfs(["runtim"]).unwrap()["runtim"], 1);
        assert_eq!(db.keyword_docs().unwrap(), 1);
    }

    #[test]
    fn tags_occurring_together() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, ids) = feed_with_entries(&mut db, "u", 3);
        let (g, more) = feed_with_entries(&mut db, "v", 2);
        db.set_feed_tags(f.id, &["rust".into()]).unwrap();
        db.set_feed_tags(g.id, &["rust".into()]).unwrap();
        for &id in ids.iter().chain(&more[..1]) {
            db.set_entry_tag(id, "tokio", TagState::Accepted, TagSource::User)
                .unwrap();
        }
        db.set_entry_tag(more[1], "guess", TagState::Auto, TagSource::Keyword)
            .unwrap();
        let pairs = db.tag_pairs(4).unwrap();
        assert_eq!(
            pairs,
            vec![
                TagPair {
                    a: "rust".into(),
                    b: "tokio".into(),
                    a_entries: 5,
                    b_entries: 4,
                    both: 4,
                    feeds: 2
                },
                TagPair {
                    a: "tokio".into(),
                    b: "rust".into(),
                    a_entries: 4,
                    b_entries: 5,
                    both: 4,
                    feeds: 2
                },
            ],
            "automatic tags don't count"
        );
    }

    #[test]
    fn tag_list_counts_feeds_and_latest_entry() {
        let mut db = Db::open_in_memory().unwrap();
        let (f, _) = feed_with_entries(&mut db, "u", 1);
        let (g, ids) = feed_with_entries(&mut db, "v", 1);
        db.set_feed_tags(f.id, &["Tech".into()]).unwrap();
        db.set_feed_tags(g.id, &["Tech".into()]).unwrap();
        db.set_entry_tag(ids[0], "solo", TagState::Accepted, TagSource::User)
            .unwrap();
        let tags = db.tag_list().unwrap();
        let summary: Vec<_> = tags
            .iter()
            .map(|t| (t.summary.name.as_str(), t.feeds, t.summary.total))
            .collect();
        assert_eq!(summary, vec![("solo", 0, 1), ("Tech", 2, 2)]);
        assert!(tags.iter().all(|t| t.latest.is_some()));
    }

    #[test]
    fn upgrading_applies_pending_suggestions() {
        let conn = Connection::open_in_memory().unwrap();
        // Every migration before the one that added auto tags (14).
        let before = 13;
        for m in &MIGRATIONS[..before] {
            conn.execute_batch(m).unwrap();
        }
        conn.pragma_update(None, "user_version", before as i64)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO feeds (id, url, title, created_at) VALUES (1, 'u', 't', ''); \
             INSERT INTO tags (id, name) VALUES (1, 'cat'), (2, 'word'), (3, 'Tech'), \
               (4, 'noisy'); \
             INSERT INTO feed_tags VALUES (1, 3); \
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 8) \
             INSERT INTO entries (id, feed_id, guid, title, content, fetched_at) \
               SELECT i, 1, i, 't', '', '' FROM n; \
             INSERT INTO entry_tags VALUES \
               (1, 1, 'suggested', 'category'), (1, 2, 'suggested', 'keyword'), \
               (2, 3, 'suggested', 'keyword'), (1, 4, 'suggested', 'page'); \
             INSERT INTO entry_tags \
               SELECT id, 4, 'rejected', 'page' FROM entries WHERE id BETWEEN 2 AND 5; \
             INSERT INTO entry_tags \
               SELECT id, 4, 'accepted', 'page' FROM entries WHERE id >= 6;",
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        assert_eq!(
            states(&db, 1),
            vec![
                ("cat".into(), "auto"),
                ("noisy".into(), "suggested"), // rejected 4 times out of 7
                ("word".into(), "suggested"),  // a new word
            ]
        );
        assert_eq!(
            states(&db, 2),
            vec![("noisy".into(), "rejected"), ("Tech".into(), "auto")],
            "a keyword naming a feed tag"
        );
        let categories: Vec<(i64, String)> = db
            .conn
            .prepare("SELECT entry_id, name FROM entry_categories")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(categories, vec![(1, "cat".into())], "categories kept apart");
    }

    #[test]
    fn entry_tags_in_tag_views_and_counts() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        db.set_feed_tags(a.id, &["rust".into()]).unwrap();
        db.insert_entries(a.id, &[entry("a1"), entry("a2")])
            .unwrap();
        db.insert_entries(b.id, &[entry("b1"), entry("b2")])
            .unwrap();
        let b1 = db
            .entries_for_feed(b.id)
            .unwrap()
            .into_iter()
            .find(|e| e.guid == "b1")
            .unwrap();
        let a1 = db
            .entries_for_feed(a.id)
            .unwrap()
            .into_iter()
            .find(|e| e.guid == "a1")
            .unwrap();
        db.set_entry_tag(b1.id, "Rust", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(a1.id, "rust", TagState::Accepted, TagSource::User)
            .unwrap(); // also via feed
        db.set_entry_tag(b1.id, "solo", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(b1.id, "pending", TagState::Suggested, TagSource::Rule)
            .unwrap();

        assert_eq!(
            db.entries_for_tag("rust").unwrap().len(),
            3,
            "feed's two plus b1"
        );
        let sums: Vec<_> = db
            .tag_summaries()
            .unwrap()
            .into_iter()
            .map(|t| (t.name, t.unread, t.total))
            .collect();
        assert_eq!(
            sums,
            vec![("rust".into(), 3, 3), ("solo".into(), 1, 1)],
            "no double counting; suggestions aren't tags yet"
        );
        assert_eq!(db.mark_tag_read("rust").unwrap(), 3);

        // Renaming onto another tag merges entry tags too.
        db.rename_tag("solo", Some("rust")).unwrap();
        assert_eq!(db.entry(b1.id).unwrap().unwrap().tags, vec!["rust"]);
    }

    #[test]
    fn tag_counts_match_the_tag_views() {
        // Overlapping feed tags, entry tags on tagged and untagged feeds,
        // and a mix of read states: every tag's counts must equal what
        // opening the tag shows.
        let mut db = Db::open_in_memory().unwrap();
        let mut all = Vec::new();
        for f in 0..4 {
            let feed = db.add_feed(&format!("u{f}"), &format!("F{f}")).unwrap();
            let tags: Vec<String> = ["a", "b", "c"]
                .iter()
                .take(f)
                .map(|t| t.to_string())
                .collect();
            db.set_feed_tags(feed.id, &tags).unwrap();
            let entries: Vec<NewEntry> = (0..5).map(|i| entry(&format!("{f}-{i}"))).collect();
            db.insert_entries(feed.id, &entries).unwrap();
            all.extend(db.entries_for_feed(feed.id).unwrap());
        }
        for (i, e) in all.iter().enumerate() {
            if i % 3 == 0 {
                db.set_read(e.id, true).unwrap();
            }
            if i % 4 == 0 {
                db.set_entry_tag(e.id, "a", TagState::Accepted, TagSource::User)
                    .unwrap();
            }
            if i % 7 == 0 {
                db.set_entry_tag(e.id, "solo", TagState::Accepted, TagSource::User)
                    .unwrap();
            }
            if i % 5 == 0 {
                db.set_entry_tag(e.id, "b", TagState::Suggested, TagSource::Rule)
                    .unwrap();
            }
        }
        let sums = db.tag_summaries().unwrap();
        assert_eq!(sums.len(), 4);
        for t in sums {
            let entries = db.entries_for_tag(&t.name).unwrap();
            let unread = entries.iter().filter(|e| !e.read).count() as i64;
            assert_eq!(
                (t.total, t.unread),
                (entries.len() as i64, unread),
                "{}",
                t.name
            );
        }
    }

    #[test]
    fn lists_skip_content_but_entry_loads_it() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("u", "t").unwrap();
        db.insert_entries(f.id, &[entry("1")]).unwrap();
        let listed = &db.inbox_entries().unwrap()[0];
        assert_eq!(listed.content, "");
        assert_eq!(db.entry(listed.id).unwrap().unwrap().content, "<p>hi</p>");
    }

    #[test]
    fn counts_use_the_covering_index() {
        let db = Db::open_in_memory().unwrap();
        let plan = |sql: &str| -> String {
            let mut stmt = db
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(3)).unwrap();
            rows.map(Result::unwrap).collect::<Vec<_>>().join("; ")
        };
        let stats = plan("SELECT COUNT(*), SUM(read), SUM(starred), SUM(archived) FROM entries");
        assert!(stats.contains("COVERING INDEX entries_counts"), "{stats}");
        let per_feed = plan(
            "SELECT e.feed_id, SUM(e.read) FROM feeds f LEFT JOIN entries e ON e.feed_id = f.id GROUP BY f.id",
        );
        assert!(per_feed.contains("entries_counts"), "{per_feed}");
    }

    #[test]
    fn retag_recomputes_rule_suggestions() {
        let mut db = Db::open_in_memory().unwrap();
        let f = db.add_feed("https://u", "t").unwrap();
        let mut a = entry("a");
        a.title = "About Rust".into();
        db.insert_entries(f.id, &[a, entry("b")]).unwrap();
        let ids: Vec<_> = db
            .entries_for_feed(f.id)
            .unwrap()
            .into_iter()
            .map(|e| (e.guid, e.id))
            .collect();
        let id = |g: &str| ids.iter().find(|(guid, _)| guid == g).unwrap().1;
        db.set_entry_tag(id("b"), "lang", TagState::Rejected, TagSource::Rule)
            .unwrap();

        let rule = |subject: &Subject<'_>, _: &dyn Fn(&str) -> bool| {
            let mut out = vec![suggestion("lang", TagSource::Rule, false)];
            if subject.title.contains("Rust") {
                out.push(suggestion("rust", TagSource::Rule, false));
            }
            out
        };
        assert_eq!(
            db.retag(rule).unwrap(),
            2,
            "rust + lang on a; b's lang stays rejected"
        );
        assert_eq!(states(&db, id("b")), vec![("lang".into(), "rejected")]);
        assert_eq!(db.retag(|_, _| Vec::new()).unwrap(), 0);
        assert!(
            db.entry_tags(id("a")).unwrap().is_empty(),
            "stale rule suggestions go away"
        );
    }

    #[test]
    fn training_examples_and_model_version() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        let b = db.add_feed("b", "B").unwrap();
        let c = db.add_feed("c", "C").unwrap();
        for (f, g) in [(&a, "a"), (&b, "b"), (&c, "c")] {
            db.insert_entries(f.id, &[entry(&format!("{g}1")), entry(&format!("{g}2"))])
                .unwrap();
        }
        let v0 = db.tag_model_version().unwrap();
        db.set_feed_tags(a.id, &["shared".into(), "solo".into()])
            .unwrap();
        db.set_feed_tags(b.id, &["shared".into()]).unwrap();
        let c1 = db.entries_for_feed(c.id).unwrap()[0].id;
        db.set_entry_tag(c1, "picked", TagState::Accepted, TagSource::User)
            .unwrap();
        db.set_entry_tag(c1, "nope", TagState::Rejected, TagSource::User)
            .unwrap();
        assert!(
            db.tag_model_version().unwrap() > v0,
            "user tag changes bump the version"
        );

        let mut tags: Vec<String> = db
            .training_examples(10)
            .unwrap()
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        tags.sort();
        assert_eq!(
            tags,
            vec!["picked", "shared", "shared", "shared", "shared"],
            "a tag on one feed (solo) and rejected tags don't teach"
        );
        assert_eq!(
            db.training_examples(1).unwrap().len(),
            2,
            "most recent per tag"
        );

        // Automatic suggestions don't change the version.
        let v = db.tag_model_version().unwrap();
        db.suggest_tags(
            c.id,
            &[("c2", vec![suggestion("x", TagSource::Rule, true)])],
        )
        .unwrap();
        assert_eq!(db.tag_model_version().unwrap(), v);
        assert!(
            db.entry_tags(db.entry_id(c.id, "c2").unwrap().unwrap())
                .unwrap()
                .iter()
                .any(|t| t.tag == "x" && t.state == TagState::Accepted)
        );
        let examples = db.training_examples(10).unwrap();
        assert!(
            !examples.iter().any(|(t, _)| t == "x"),
            "a rule's tags aren't yours to learn from"
        );
    }

    #[test]
    fn deleting_the_last_feed_removes_its_tags() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_feed("a", "A").unwrap();
        db.set_feed_tags(a.id, &["Solo".into()]).unwrap();
        db.set_collapsed("Solo", true).unwrap();
        db.delete_feed(a.id).unwrap();
        let b = db.add_feed("b", "B").unwrap();
        db.set_feed_tags(b.id, &["Solo".into()]).unwrap();
        assert!(
            db.collapsed_tags().unwrap().is_empty(),
            "a fresh tag, not the old one"
        );
    }

    #[test]
    fn migrates_folders_to_tags() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..8] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 8).unwrap();
        for (id, folder) in [
            (1, Some("Tech")),
            (2, Some("tech")),
            (3, Some("News")),
            (4, None),
        ] {
            conn.execute(
                "INSERT INTO feeds (id, url, title, created_at, folder) VALUES (?1, ?1, ?1, '', ?2)",
                params![id, folder],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO collapsed_folders (name) VALUES ('News')", [])
            .unwrap();
        let db = Db::init(conn).unwrap();
        assert_eq!(tags_of(&db, 1), vec!["Tech"]);
        assert_eq!(tags_of(&db, 2), vec!["Tech"], "case variants merge");
        assert_eq!(tags_of(&db, 3), vec!["News"]);
        assert!(tags_of(&db, 4).is_empty());
        assert_eq!(
            db.collapsed_tags().unwrap().into_iter().collect::<Vec<_>>(),
            vec!["News"]
        );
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

        // A tag only the deleted entry has goes with it.
        let read = db.entries_for_feed(f.id).unwrap();
        let read = read.iter().find(|e| e.guid == "read").unwrap().id;
        db.set_entry_tag(read, "Fleeting", TagState::Accepted, TagSource::User)
            .unwrap();

        let cutoff = now - TimeDelta::days(30);
        assert_eq!(db.delete_old_read(cutoff).unwrap(), 1);
        assert!(db.entry(in_inbox).unwrap().is_some());
        assert!(!db.tag_names().unwrap().iter().any(|t| t == "Fleeting"));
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

        // Once the feed stops listing it (and a while has passed), its
        // tombstone goes.
        let listed: HashSet<&str> = ["recent", "starred", "unread"].into();
        let soon = Utc::now() + TimeDelta::days(1);
        assert_eq!(db.forget_deleted(f.id, &HashSet::new(), soon).unwrap(), 0);
        let all_guids: HashSet<&str> = all.iter().map(|e| e.guid.as_str()).collect();
        assert_eq!(
            db.forget_deleted(f.id, &all_guids, soon).unwrap(),
            0,
            "still listed"
        );
        assert_eq!(
            db.forget_deleted(f.id, &listed, Utc::now() - TimeDelta::days(1))
                .unwrap(),
            0,
            "too recent"
        );
        let dropped = db.forget_deleted(f.id, &listed, soon).unwrap();
        assert!(dropped > 0);

        // Deleting the feed forgets its deleted entries too.
        db.delete_feed(f.id).unwrap();
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM deleted_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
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
        assert_eq!(
            a.etag.as_deref(),
            Some("e"),
            "validators came from the new URL"
        );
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
