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
    /// Tags on this entry itself (accepted or applied automatically),
    /// sorted. Its feed's tags are separate.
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
    /// What keyword suggestions need, worked out on the fetch worker (see
    /// `keywords::analyze`); empty until then.
    pub analysis: crate::keywords::Analysis,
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
    /// Implied by another of the entry's tags (`[tags.implies]`).
    Implied,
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
            TagSource::Implied => "implied",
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
            "implied" => TagSource::Implied,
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
    /// Applied by dear without asking. Counts like an accepted tag, but
    /// isn't used to learn from until the user keeps it.
    Auto,
    /// Added or kept by the user (or by an `accept` rule).
    Accepted,
    /// Rejected suggestions are kept so they are never suggested again.
    Rejected,
}

impl TagState {
    pub fn as_str(self) -> &'static str {
        match self {
            TagState::Suggested => "suggested",
            TagState::Auto => "auto",
            TagState::Accepted => "accepted",
            TagState::Rejected => "rejected",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "accepted" => TagState::Accepted,
            "auto" => TagState::Auto,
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

/// A tag as listed on the Tags tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagInfo {
    pub summary: TagSummary,
    /// Feeds with the tag.
    pub feeds: i64,
    /// Never applied automatically, only suggested.
    pub muted: bool,
    /// How the automatic tagging went over stored entries (see
    /// [`AutoStats`]).
    pub auto: AutoStats,
    /// Newest entry with the tag (RFC 3339), for sorting by recent use.
    pub latest: Option<String>,
}

/// How often dear put a tag on entries (applied it, or suggested it and the
/// user decided) and how often the user removed or rejected it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoStats {
    pub applied: i64,
    pub removed: i64,
}

impl AutoStats {
    /// Decisions needed before the removal rate counts.
    pub const MIN_APPLIED: i64 = 5;

    /// Whether the user removes this tag often enough (more than half the
    /// time, over at least [`Self::MIN_APPLIED`]) that it should only be
    /// suggested.
    pub fn demoted(self) -> bool {
        self.applied >= Self::MIN_APPLIED && self.removed * 2 > self.applied
    }

    /// Whether there are enough decisions to judge.
    pub fn known(self) -> bool {
        self.applied >= Self::MIN_APPLIED
    }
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
    let name = clean.trim_start_matches('#').replace(',', " ");
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!name.is_empty()).then_some(name)
}

/// What makes two tag names the same tag: case (ASCII, like the database's
/// NOCASE), `-` / `_` versus spaces, and the plural of the last word don't
/// count, so "Machine-Learning" and "machine learning" are one tag, and so
/// are "Video Games" and "video game", and "APIs" and "API". Stored in
/// `tags.key`; bump `TAG_KEY_VERSION` when this changes.
pub fn tag_key(name: &str) -> String {
    let spaced = name.replace(['-', '_'], " ");
    let mut words: Vec<&str> = spaced.split_whitespace().collect();
    let last = words
        .pop()
        .map(|w| match acronym_plural(w) {
            Some(acronym) => acronym.to_ascii_lowercase(),
            None => singular(&w.to_ascii_lowercase()),
        })
        .unwrap_or_default();
    let mut key: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    key.push(last);
    key.join(" ")
}

/// Changes whenever `tag_key` does, so stored keys are recomputed.
pub const TAG_KEY_VERSION: i64 = 2;

/// "APIs" is the plural of "API": capitals (two or more) and a lowercase
/// s. Told apart by case, so "analysis" and "basis" are left alone.
fn acronym_plural(word: &str) -> Option<&str> {
    word.strip_suffix('s').filter(|a| is_acronym(a))
}

/// Two or more capitals or digits, at least one a capital ("API", "MP3").
fn is_acronym(word: &str) -> bool {
    word.len() >= 2
        && word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_uppercase())
}

/// Whether a tag name's last word is an acronym ("REST API"). Written in
/// lowercase, its plural ("rest apis") can't be told from a word like
/// "analysis" by itself, so the database merges the two only when the
/// acronym tag exists (see `db::resolve_tag`).
pub fn ends_in_acronym(name: &str) -> bool {
    name.split([' ', '-', '_'])
        .next_back()
        .is_some_and(is_acronym)
}

/// A key both the singular and plural of an English noun map to: "games"
/// and "game" give "game", "stories" and "story" "story", "movies" and
/// "movie" "movy", "caches" and "cache" "cach", "boxes" and "box" "box".
/// Only for plain ASCII words of four letters or more; words that merely
/// end in s ("news", "series", "status", "analysis", "class") are left
/// alone. Not a real singular: it only has to be the same for both forms.
fn singular(word: &str) -> String {
    /// Words ending in s that aren't plurals (or whose singular is
    /// something else).
    const KEEP: &[&str] = &[
        "athletics",
        "chaos",
        "economics",
        "ethics",
        "gymnastics",
        "kudos",
        "mathematics",
        "means",
        "news",
        "physics",
        "politics",
        "series",
        "species",
    ];
    let w = word;
    if w.len() < 4
        || !w.bytes().all(|b| b.is_ascii_lowercase())
        || KEEP.binary_search(&w).is_ok()
        || ["ss", "us", "is"].iter().any(|end| w.ends_with(end))
    {
        return w.to_string();
    }
    let sibilant = |stem: &str| {
        ["s", "x", "z", "ch", "sh"]
            .iter()
            .any(|e| stem.ends_with(e))
    };
    if let Some(stem) = w.strip_suffix("ies").or_else(|| w.strip_suffix("ie")) {
        return format!("{stem}y");
    }
    if let Some(stem) = w.strip_suffix("es").filter(|s| sibilant(s)) {
        return stem.to_string();
    }
    if let Some(stem) = w.strip_suffix('e').filter(|s| sibilant(s)) {
        return stem.to_string();
    }
    w.strip_suffix('s').unwrap_or(w).to_string()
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
            tag_name(" machine \t learning ").as_deref(),
            Some("machine learning")
        );
        assert_eq!(tag_key("Machine-Learning"), tag_key("machine_learning"));
        assert_eq!(tag_key("Machine-Learning"), "machine learning");
    }

    #[test]
    fn plurals_are_the_same_tag() {
        let same = [
            ("Video Games", "video game"),
            ("unions", "Union"),
            ("stories", "story"),
            ("movies", "movie"),
            ("caches", "cache"),
            ("matches", "match"),
            ("boxes", "box"),
            ("cases", "case"),
            ("classes", "class"),
            ("licenses", "license"),
            ("sizes", "size"),
            ("APIs", "API"),
            ("REST APIs", "rest api"),
            ("URLs", "url"),
            ("IDEs", "IDE"),
            ("CDs", "cd"),
            ("MP3s", "mp3"),
            ("data centers", "Data-Center"),
        ];
        for (a, b) in same {
            assert_eq!(tag_key(a), tag_key(b), "{a} / {b}");
        }
        let different = [
            ("news", "new"),
            ("series", "sery"),
            ("status", "statu"),
            ("analysis", "analysi"),
            ("chess", "ches"),
            ("bus", "bu"),
            ("games night", "game night"), // only the last word
            ("café", "cafés"),
            ("AWS", "AW"), // capital S: not a plural
            ("iOS", "io"),
            ("Ss", "s"),
            ("apis", "API"), // by itself; see `db::resolve_tag`
        ];
        for (a, b) in different {
            assert_ne!(tag_key(a), tag_key(b), "{a} / {b}");
        }
        assert!(ends_in_acronym("REST API") && ends_in_acronym("mp3-MP3"));
        assert!(!ends_in_acronym("APIs") && !ends_in_acronym("Api") && !ends_in_acronym("A"));
        assert_eq!(tag_key("  Rust  "), "rust");
        assert_eq!(tag_key(""), "");
        assert_eq!(
            tag_name("\u{1b}[31mred\u{7}\u{202e}").as_deref(),
            Some("[31mred")
        );
    }
}
