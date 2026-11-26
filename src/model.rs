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
    /// HTML (or plain text) body. Only loaded by `Db::entry`; empty in
    /// lists, which never show it.
    pub content: String,
    pub read: bool,
    pub starred: bool,
    /// Done with: hidden from the dashboard. Archived entries are always read.
    pub archived: bool,
    /// Tags on this entry itself (accepted), sorted. Its feed's tags are
    /// separate.
    pub tags: Vec<String>,
    /// Suggested tags waiting to be accepted or rejected, sorted.
    pub suggested: Vec<String>,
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
    /// The feed's own categories for this entry (`<category>`), tidied.
    pub categories: Vec<String>,
    /// Word counts for keyword suggestions, computed on the fetch worker
    /// (see `keywords::terms`).
    pub terms: Vec<(String, u32)>,
}

/// Where a tag suggestion came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagSource {
    /// The feed's `<category>` for the entry.
    Category,
    /// A `[[tags.rules]]` rule from the config.
    Rule,
    /// A frequent but distinctive word (`[tags] keywords`).
    Keyword,
    /// Similar to entries you gave this tag (`[tags] learned`).
    Learned,
    /// The article page's own metadata (the `page-metadata` plugin).
    Page,
    /// A plugin.
    Plugin,
    /// Added by the user.
    User,
}

impl TagSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TagSource::Category => "category",
            TagSource::Rule => "rule",
            TagSource::Keyword => "keyword",
            TagSource::Learned => "learned",
            TagSource::Page => "page",
            TagSource::Plugin => "plugin",
            TagSource::User => "user",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "category" => TagSource::Category,
            "rule" => TagSource::Rule,
            "keyword" => TagSource::Keyword,
            "learned" => TagSource::Learned,
            "page" => TagSource::Page,
            "plugin" => TagSource::Plugin,
            _ => TagSource::User,
        }
    }
}

/// A tag proposed for an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub tag: String,
    pub source: TagSource,
    /// Apply it directly instead of suggesting it (rules with `accept`).
    pub accept: bool,
}

/// What the user decided about a tag on an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagState {
    Suggested,
    Accepted,
    /// Rejected suggestions are kept so they are never suggested again.
    Rejected,
}

impl TagState {
    pub fn as_str(self) -> &'static str {
        match self {
            TagState::Suggested => "suggested",
            TagState::Accepted => "accepted",
            TagState::Rejected => "rejected",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "accepted" => TagState::Accepted,
            "rejected" => TagState::Rejected,
            _ => TagState::Suggested,
        }
    }
}

/// One tag on an entry, as shown in the tags panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryTag {
    pub tag: String,
    pub state: TagState,
    pub source: TagSource,
}

/// A tag with counts over every entry it covers (its feeds' entries plus
/// entries tagged directly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSummary {
    pub name: String,
    pub unread: i64,
    pub total: i64,
    pub collapsed: bool,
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

/// Tidy a tag name: control and invisible characters removed (tags come
/// from untrusted feeds and pages), trimmed, without a leading `#`, and with
/// commas (which separate tags) turned into spaces. `None` if nothing is
/// left.
pub fn tag_name(raw: &str) -> Option<String> {
    let clean = crate::feed::clean_line(raw);
    let name = clean.trim_start_matches('#').trim().replace(',', " ");
    (!name.is_empty()).then_some(name)
}

/// Split a comma-separated list of tags, tidying each and dropping
/// duplicates (ignoring case), in order.
pub fn parse_tags(list: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    list.split(',')
        .filter_map(tag_name)
        .filter(|name| seen.insert(name.to_lowercase()))
        .collect()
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
        assert_eq!(
            tag_name("\u{1b}[31mred\u{7}\u{202e}").as_deref(),
            Some("[31mred")
        );
    }
}
