//! Plain data types shared between the database, fetcher, plugins and UI.

use chrono::{DateTime, Utc};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Feed {
    pub id: i64,
    pub url: String,
    pub title: String,
    /// Tag names, sorted case-insensitively.
    pub tags: Vec<String>,
    pub last_fetched: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// HTTP validators from the last successful fetch, sent back so the
    /// server can answer 304 Not Modified.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Consecutive failed fetches; drives the backoff.
    pub failures: i64,
    /// Don't auto-refresh before this (backoff or the server's Retry-After).
    pub next_fetch_after: Option<DateTime<Utc>>,
    /// The server said the feed is gone (HTTP 410); not auto-refreshed.
    pub gone: bool,
}

/// A feed plus its read/unread counts.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedSummary {
    pub feed: Feed,
    pub unread: i64,
    pub total: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub feed_id: i64,
    pub feed_title: String,
    pub guid: String,
    pub title: String,
    pub link: Option<String>,
    pub author: Option<String>,
    pub published: Option<DateTime<Utc>>,
    /// HTML (or plain text) body.
    pub content: String,
    pub read: bool,
    pub starred: bool,
    /// Done with: hidden from the dashboard. Archived entries are always read.
    pub archived: bool,
}

/// An entry as parsed from a feed, before it has been stored.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NewEntry {
    pub guid: String,
    pub title: String,
    pub link: Option<String>,
    pub author: Option<String>,
    pub published: Option<DateTime<Utc>>,
    pub content: String,
}

/// Aggregate counts across all feeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub feeds: i64,
    pub entries: i64,
    pub unread: i64,
    pub read: i64,
    pub starred: i64,
    /// Entries on the dashboard (not archived).
    pub inbox: i64,
    /// Lifetime number of times an entry was marked read (never decreases).
    pub lifetime_read: i64,
}

/// Tidy a tag name: trimmed, without a leading `#`, and with commas (which
/// separate tags) turned into spaces. `None` if nothing is left.
pub fn tag_name(raw: &str) -> Option<String> {
    let name = raw.trim().trim_start_matches('#').trim().replace(',', " ");
    (!name.is_empty()).then_some(name)
}

/// Split a comma-separated list of tags, tidying each and dropping
/// duplicates (ignoring case), in order.
pub fn parse_tags(list: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for name in list.split(',').filter_map(tag_name) {
        if !tags.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
            tags.push(name);
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_lists() {
        assert_eq!(
            parse_tags(" rust, #Tech,, rust ,RUST, news "),
            vec!["rust", "Tech", "news"]
        );
        assert_eq!(tag_name("  #  "), None);
    }
}
