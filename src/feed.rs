//! Fetching and parsing RSS / Atom / JSON feeds.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::model::NewEntry;

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub entries: Vec<NewEntry>,
}

/// Source of raw feed bytes. Abstracted so tests (and plugins in the future)
/// can supply feeds without hitting the network.
pub trait Fetcher: Send + Sync {
    fn fetch(&self, url: &str) -> Result<Vec<u8>>;
}

pub struct HttpFetcher {
    agent: ureq::Agent,
}

impl HttpFetcher {
    pub fn new(timeout: Duration) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .user_agent(concat!("dear/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self { agent }
    }
}

impl Fetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>> {
        let mut resp = self
            .agent
            .get(url)
            .call()
            .with_context(|| format!("GET {url}"))?;
        Ok(resp
            .body_mut()
            .with_config()
            .limit(32 * 1024 * 1024)
            .read_to_vec()?)
    }
}

pub fn parse(bytes: &[u8]) -> Result<ParsedFeed> {
    let feed = feed_rs::parser::parse(bytes).context("parsing feed")?;
    let entries = feed
        .entries
        .into_iter()
        .map(|e| {
            let link = e.links.first().map(|l| l.href.clone());
            let content = e
                .content
                .and_then(|c| c.body)
                .or_else(|| e.summary.map(|s| s.content))
                .unwrap_or_default();
            NewEntry {
                guid: if e.id.is_empty() {
                    link.clone().unwrap_or_default()
                } else {
                    e.id
                },
                title: e
                    .title
                    .map(|t| t.content.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "(untitled)".into()),
                link,
                author: e.authors.first().and_then(|a| a.name.clone()),
                published: e.published.or(e.updated),
                content,
            }
        })
        .collect();
    Ok(ParsedFeed {
        title: feed
            .title
            .map(|t| t.content.trim().to_string())
            .filter(|t| !t.is_empty()),
        entries,
    })
}

#[cfg(test)]
pub(crate) const SAMPLE_RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
  <title>Sample Feed</title>
  <link>https://example.com</link>
  <item>
    <title>First post</title>
    <link>https://example.com/1?utm_source=rss&amp;id=1</link>
    <guid>post-1</guid>
    <pubDate>Mon, 02 Nov 2026 10:00:00 GMT</pubDate>
    <description>&lt;p&gt;Hello &lt;b&gt;world&lt;/b&gt;&lt;/p&gt;</description>
  </item>
  <item>
    <title>Second post</title>
    <link>https://example.com/2</link>
    <description>Plain text</description>
  </item>
</channel></rss>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss() {
        let f = parse(SAMPLE_RSS.as_bytes()).unwrap();
        assert_eq!(f.title.as_deref(), Some("Sample Feed"));
        assert_eq!(f.entries.len(), 2);
        let e = &f.entries[0];
        assert_eq!(e.guid, "post-1");
        assert_eq!(e.title, "First post");
        assert!(e.content.contains("<b>world</b>"));
        assert!(e.published.is_some());
        // no explicit guid: feed-rs generates a stable id
        assert!(!f.entries[1].guid.is_empty());
    }

    #[test]
    fn parses_atom() {
        let atom = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <title>Atom</title><id>urn:x</id><updated>2026-01-01T00:00:00Z</updated>
          <entry><title>A</title><id>urn:a</id><updated>2026-01-01T00:00:00Z</updated>
            <content type="html">&lt;i&gt;x&lt;/i&gt;</content></entry>
        </feed>"#;
        let f = parse(atom.as_bytes()).unwrap();
        assert_eq!(f.entries[0].guid, "urn:a");
        assert_eq!(f.entries[0].content, "<i>x</i>");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"not a feed").is_err());
    }
}
