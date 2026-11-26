//! OPML import and export, the standard format for moving subscriptions
//! between feed readers.
//!
//! Folders (nested `<outline>`s) are flattened on import since dear has no
//! folders yet.

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use quick_xml::escape::escape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::db::Db;
use crate::model::Feed;

/// A subscription read from an OPML file.
#[derive(Debug, Clone, PartialEq)]
pub struct Outline {
    pub url: String,
    /// Empty if the file gave no title.
    pub title: String,
}

/// Read every outline that has an `xmlUrl` from an OPML document.
pub fn parse(xml: &str) -> Result<Vec<Outline>> {
    let mut reader = Reader::from_str(xml);
    let mut seen_root = false;
    let mut outlines = Vec::new();
    loop {
        let event = reader
            .read_event()
            .with_context(|| format!("invalid XML at byte {}", reader.buffer_position()))?;
        let el = match event {
            Event::Start(el) | Event::Empty(el) => el,
            Event::Eof => break,
            _ => continue,
        };
        let name = el.local_name();
        if !seen_root {
            if !name.as_ref().eq_ignore_ascii_case("opml") {
                bail!("not an OPML file (root element is not <opml>)");
            }
            seen_root = true;
        } else if name.as_ref().eq_ignore_ascii_case("outline")
            && let Some(outline) = outline(&el)?
        {
            outlines.push(outline);
        }
    }
    if !seen_root {
        bail!("not an OPML file (empty document)");
    }
    Ok(outlines)
}

/// Convert an `<outline>` element, or `None` if it is a folder (no `xmlUrl`).
fn outline(el: &BytesStart<'_>) -> Result<Option<Outline>> {
    let (mut url, mut title, mut text) = (None, None, None);
    for attr in el.attributes() {
        let attr = attr?;
        let value = attr
            .normalized_value(XmlVersion::Implicit1_0)?
            .trim()
            .to_string();
        // Some exporters lowercase attribute names, so match case-insensitively.
        let key = attr.key.local_name();
        let key = key.as_ref();
        if key.eq_ignore_ascii_case("xmlUrl") {
            url = Some(value);
        } else if key.eq_ignore_ascii_case("title") {
            title = Some(value);
        } else if key.eq_ignore_ascii_case("text") {
            text = Some(value);
        }
    }
    Ok(url.filter(|u| !u.is_empty()).map(|url| Outline {
        url,
        title: title.filter(|t| !t.is_empty()).or(text).unwrap_or_default(),
    }))
}

/// Render feeds as an OPML 2.0 document.
pub fn write(feeds: &[Feed]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <opml version=\"2.0\">\n  \
         <head><title>dear subscriptions</title></head>\n  \
         <body>\n",
    );
    for f in feeds {
        let title = escape(f.title.as_str());
        let url = escape(f.url.as_str());
        out.push_str(&format!(
            "    <outline type=\"rss\" text=\"{title}\" title=\"{title}\" xmlUrl=\"{url}\"/>\n"
        ));
    }
    out.push_str("  </body>\n</opml>\n");
    out
}

#[derive(Debug, Default, PartialEq)]
pub struct ImportSummary {
    pub added: Vec<Feed>,
    /// Outlines skipped because the URL was already subscribed (or repeated).
    pub skipped: usize,
}

/// Subscribe to every feed in an OPML document that isn't already present.
/// Feeds are not fetched.
pub fn import(db: &Db, xml: &str) -> Result<ImportSummary> {
    let mut known: HashSet<String> = db.feeds()?.into_iter().map(|f| f.url).collect();
    let mut summary = ImportSummary::default();
    for o in parse(xml)? {
        if known.insert(o.url.clone()) {
            summary.added.push(db.add_feed(&o.url, &o.title)?);
        } else {
            summary.skipped += 1;
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
    <opml version="1.0">
      <head><title>Mine</title></head>
      <body>
        <outline text="Tech">
          <outline type="rss" text="Rust Blog" xmlUrl="https://blog.rust-lang.org/feed.xml"/>
          <outline text="Text only" title="" xmlurl="https://a.example/rss" />
        </outline>
        <outline title="Q &amp; A" xmlUrl="https://b.example/rss?x=1&amp;y=2"></outline>
        <outline xmlUrl="https://blog.rust-lang.org/feed.xml"/>
        <outline xmlUrl=""/>
      </body>
    </opml>"#;

    #[test]
    fn parses_nested_and_attribute_variants() {
        let o = parse(SAMPLE).unwrap();
        let pairs: Vec<_> = o
            .iter()
            .map(|o| (o.url.as_str(), o.title.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("https://blog.rust-lang.org/feed.xml", "Rust Blog"),
                ("https://a.example/rss", "Text only"),
                ("https://b.example/rss?x=1&y=2", "Q & A"),
                ("https://blog.rust-lang.org/feed.xml", ""),
            ]
        );
    }

    #[test]
    fn rejects_non_opml() {
        assert!(parse("<rss><channel/></rss>").is_err());
        assert!(parse("").is_err());
        assert!(parse("<opml><body><outline").is_err());
    }

    #[test]
    fn import_skips_duplicates() {
        let db = Db::open_in_memory().unwrap();
        db.add_feed("https://a.example/rss", "Existing").unwrap();
        let s = import(&db, SAMPLE).unwrap();
        assert_eq!(s.added.len(), 2);
        assert_eq!(s.skipped, 2);
        assert_eq!(db.feeds().unwrap().len(), 3);
        // Missing title falls back to the URL, like `dear add`.
        let again = import(&db, SAMPLE).unwrap();
        assert_eq!((again.added.len(), again.skipped), (0, 4));
    }

    #[test]
    fn export_round_trips() {
        let db = Db::open_in_memory().unwrap();
        db.add_feed("https://b.example/rss?x=1&y=2", "Q & \"A\" <b>")
            .unwrap();
        db.add_feed("https://a.example/rss", "").unwrap();
        let xml = write(&db.feeds().unwrap());

        let other = Db::open_in_memory().unwrap();
        import(&other, &xml).unwrap();
        let urls_titles = |db: &Db| -> Vec<(String, String)> {
            db.feeds()
                .unwrap()
                .into_iter()
                .map(|f| (f.url, f.title))
                .collect()
        };
        assert_eq!(urls_titles(&db), urls_titles(&other));
    }
}
