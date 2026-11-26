//! Plugin interface.
//!
//! Plugins hook into the pipeline at well-defined points. Every hook has a
//! default no-op implementation, so a plugin only implements what it needs.
//! New hooks can be added later without breaking existing plugins.
//!
//! Plugins are compiled in and enabled by name in `config.toml`:
//!
//! ```toml
//! [plugins]
//! enabled = ["strip-tracking", "reading-time"]
//! ```

use crate::model::{Entry, Feed, NewEntry, Suggestion, TagSource};

pub trait Plugin: Send + Sync {
    /// Unique name used in the config file.
    fn name(&self) -> &'static str;

    /// One-line description shown by `dear plugins`.
    fn description(&self) -> &'static str {
        ""
    }

    /// Called after a feed is fetched and parsed, before entries are stored.
    /// Plugins may modify, add or remove entries.
    fn on_entries_fetched(&self, _feed: &Feed, _entries: &mut Vec<NewEntry>) {}

    /// Called with the plain-text body of an entry before it is displayed.
    fn on_render_entry(&self, _entry: &Entry, _body: &mut String) {}

    /// Propose tags for a fetched entry. They are stored as suggestions for
    /// the user to accept or reject (unless `accept` is set).
    fn suggest_tags(&self, _feed: &Feed, _entry: &NewEntry, _out: &mut Vec<Suggestion>) {}

    /// Whether this plugin wants the article page of each new entry. dear
    /// then fetches it once (through the same polite, per-host-limited pool
    /// as feeds) and passes it to `on_page`. Costs a request per entry, so
    /// plugins that want pages should be opt-in.
    fn wants_pages(&self) -> bool {
        false
    }

    /// Called with the start (up to `feed::PAGE_MAX` bytes) of a new entry's
    /// page at `url` (see `wants_pages`). Runs on a fetch worker thread.
    fn on_page(&self, _url: &str, _html: &str, _out: &mut Vec<Suggestion>) {}
}

/// Ordered collection of enabled plugins.
#[derive(Default)]
pub struct Registry {
    plugins: Vec<Box<dyn Plugin>>,
}

/// Every plugin that ships with dear.
pub fn builtin() -> Vec<Box<dyn Plugin>> {
    vec![
        Box::new(StripTracking),
        Box::new(ReadingTime),
        Box::new(PageMetadata),
    ]
}

impl Registry {
    /// Build a registry from plugin names. Returns the unknown names as an
    /// error so the user notices typos in the config.
    pub fn from_names(names: &[String]) -> Result<Self, Vec<String>> {
        let mut available = builtin();
        let mut plugins = Vec::new();
        let mut unknown = Vec::new();
        for name in names {
            match available.iter().position(|p| p.name() == name) {
                Some(i) => plugins.push(available.swap_remove(i)),
                None => unknown.push(name.clone()),
            }
        }
        if unknown.is_empty() {
            Ok(Self { plugins })
        } else {
            Err(unknown)
        }
    }

    pub fn register(&mut self, plugin: Box<dyn Plugin>) {
        self.plugins.push(plugin);
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.plugins.iter().map(|p| p.name()).collect()
    }

    pub fn entries_fetched(&self, feed: &Feed, entries: &mut Vec<NewEntry>) {
        for p in &self.plugins {
            p.on_entries_fetched(feed, entries);
        }
    }

    pub fn suggest_tags(&self, feed: &Feed, entry: &NewEntry, out: &mut Vec<Suggestion>) {
        for p in &self.plugins {
            p.suggest_tags(feed, entry, out);
        }
    }

    pub fn wants_pages(&self) -> bool {
        self.plugins.iter().any(|p| p.wants_pages())
    }

    pub fn on_page(&self, url: &str, html: &str, out: &mut Vec<Suggestion>) {
        for p in self.plugins.iter().filter(|p| p.wants_pages()) {
            p.on_page(url, html, out);
        }
    }

    pub fn render_entry(&self, entry: &Entry, body: &mut String) {
        for p in &self.plugins {
            p.on_render_entry(entry, body);
        }
    }
}

/// Suggests tags from each new entry's article page: its OpenGraph
/// `article:tag` / `article:section`, JSON-LD `keywords`, and
/// `<meta name="keywords">`. Fetches one page per new entry.
pub struct PageMetadata;

impl Plugin for PageMetadata {
    fn name(&self) -> &'static str {
        "page-metadata"
    }
    fn description(&self) -> &'static str {
        "Suggest tags from article pages' own metadata (fetches each new entry's page)"
    }
    fn wants_pages(&self) -> bool {
        true
    }
    fn on_page(&self, _url: &str, html: &str, out: &mut Vec<Suggestion>) {
        out.extend(crate::page::tags(html).into_iter().map(|tag| Suggestion {
            tag,
            source: TagSource::Page,
            accept: false,
        }));
    }
}

/// Removes `utm_*` and similar tracking parameters from entry links.
pub struct StripTracking;

const TRACKING_PREFIXES: &[&str] = &["utm_", "fbclid", "gclid", "mc_cid", "mc_eid"];

fn strip_tracking(link: &str) -> String {
    let (rest, fragment) = match link.split_once('#') {
        Some((r, f)) => (r, Some(f)),
        None => (link, None),
    };
    let mut out = match rest.split_once('?') {
        None => rest.to_string(),
        Some((base, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|kv| !kv.is_empty() && !TRACKING_PREFIXES.iter().any(|p| kv.starts_with(p)))
                .collect();
            if kept.is_empty() {
                base.to_string()
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        }
    };
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

impl Plugin for StripTracking {
    fn name(&self) -> &'static str {
        "strip-tracking"
    }
    fn description(&self) -> &'static str {
        "Remove utm_* and other tracking parameters from links"
    }
    fn on_entries_fetched(&self, _feed: &Feed, entries: &mut Vec<NewEntry>) {
        for e in entries {
            if let Some(link) = &e.link {
                e.link = Some(strip_tracking(link));
            }
        }
    }
}

/// Prepends an estimated reading time to each entry.
pub struct ReadingTime;

impl Plugin for ReadingTime {
    fn name(&self) -> &'static str {
        "reading-time"
    }
    fn description(&self) -> &'static str {
        "Show estimated reading time at the top of each entry"
    }
    fn on_render_entry(&self, _entry: &Entry, body: &mut String) {
        let words = body.split_whitespace().count();
        let minutes = words.div_ceil(230).max(1);
        *body = format!("[~{minutes} min read]\n\n{body}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_plugins_reported() {
        let err = Registry::from_names(&["reading-time".into(), "nope".into()])
            .err()
            .unwrap();
        assert_eq!(err, vec!["nope"]);
    }

    #[test]
    fn order_preserved() {
        let r = Registry::from_names(&["reading-time".into(), "strip-tracking".into()]).unwrap();
        assert_eq!(r.names(), vec!["reading-time", "strip-tracking"]);
    }

    #[test]
    fn strips_tracking() {
        assert_eq!(
            strip_tracking("https://x/a?utm_source=rss&id=1&utm_medium=x#top"),
            "https://x/a?id=1#top"
        );
        assert_eq!(strip_tracking("https://x/a?utm_source=rss"), "https://x/a");
        assert_eq!(strip_tracking("https://x/a"), "https://x/a");
        assert_eq!(
            strip_tracking("https://x/a#s?utm_x=1"),
            "https://x/a#s?utm_x=1"
        );
    }

    #[test]
    fn reading_time() {
        let entry = Entry {
            id: 1,
            feed_id: 1,
            feed_title: String::new(),
            guid: String::new(),
            title: String::new(),
            link: None,
            author: None,
            published: None,
            content: String::new(),
            read: false,
            starred: false,
            archived: false,
            tags: Vec::new(),
            suggested: Vec::new(),
        };
        let mut body = "word ".repeat(500);
        ReadingTime.on_render_entry(&entry, &mut body);
        assert!(body.starts_with("[~3 min read]"));
    }

    struct Upper;
    impl Plugin for Upper {
        fn name(&self) -> &'static str {
            "upper"
        }
        fn on_entries_fetched(&self, _f: &Feed, entries: &mut Vec<NewEntry>) {
            for e in entries {
                e.title = e.title.to_uppercase();
            }
        }
    }

    #[test]
    fn custom_plugin() {
        let mut r = Registry::default();
        r.register(Box::new(Upper));
        let feed = Feed::default();
        let mut entries = vec![NewEntry {
            title: "hi".into(),
            ..Default::default()
        }];
        r.entries_fetched(&feed, &mut entries);
        assert_eq!(entries[0].title, "HI");
    }
}
