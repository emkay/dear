//! Tags from an article page's own metadata: OpenGraph `article:tag` /
//! `article:section`, JSON-LD `keywords` / `articleSection`, and
//! `<meta name="keywords">`. Used by the opt-in `page-metadata` plugin.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::model::parse_tags;

/// At most this many tags from one page.
pub const MAX_TAGS: usize = 5;
/// A keyword list longer than this is SEO stuffing, not tags.
const MAX_LIST: usize = 15;
/// Largest JSON-LD block that is parsed.
const MAX_JSON_LD: usize = 256 * 1024;

static META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<meta\s[^>]*>").expect("valid"));
static ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#)
        .expect("valid")
});
static LD_JSON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<script[^>]*type\s*=\s*["']?application/ld\+json["']?[^>]*>(.*?)</script>"#)
        .expect("valid")
});

/// Tags a page declares about itself, best sources first: `article:tag`,
/// JSON-LD `keywords`, then sections, then `<meta name="keywords">`.
pub fn tags(html: &str) -> Vec<String> {
    let mut article_tags = Vec::new();
    let mut sections = Vec::new();
    let mut meta_keywords = Vec::new();
    for m in META.find_iter(html) {
        let attrs = attributes(m.as_str());
        let get = |name: &str| {
            attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        let key = get("property")
            .or_else(|| get("name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(content) = get("content") else {
            continue;
        };
        match key.as_str() {
            "article:tag" => article_tags.push(content.to_string()),
            "article:section" => sections.push(content.to_string()),
            "keywords" | "news_keywords" => meta_keywords.extend(split(content)),
            _ => {}
        }
    }
    let mut ld_keywords = Vec::new();
    // Skip huge JSON-LD blocks: real metadata is small, and parsing a big one
    // costs memory for nothing.
    for script in LD_JSON
        .captures_iter(html)
        .filter(|c| c[1].len() <= MAX_JSON_LD)
    {
        if let Ok(json) = serde_json::from_str::<Value>(script[1].trim()) {
            collect_ld(&json, &mut ld_keywords, &mut sections);
        }
    }
    let lists = [article_tags, ld_keywords, sections, meta_keywords];
    let all: Vec<String> = lists
        .into_iter()
        .filter(|list| list.len() <= MAX_LIST)
        .flatten()
        .map(|t| decode_entities(&t))
        .filter(|t| {
            t.chars().count() <= 40 && !t.chars().all(|c| c.is_ascii_digit() || c.is_whitespace())
        })
        .collect();
    let mut tags = parse_tags(&all.join(","));
    tags.truncate(MAX_TAGS);
    tags
}

fn attributes(tag: &str) -> Vec<(String, String)> {
    ATTR.captures_iter(tag)
        .map(|c| {
            let value = c
                .get(2)
                .or(c.get(3))
                .or(c.get(4))
                .map_or("", |m| m.as_str());
            (c[1].to_string(), value.to_string())
        })
        .collect()
}

/// Split a keywords value on commas (or semicolons).
fn split(list: &str) -> Vec<String> {
    list.split([',', ';'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// JSON-LD `keywords` (a string or an array) and `articleSection`, anywhere
/// in the document (including `@graph` and nested objects).
fn collect_ld(v: &Value, keywords: &mut Vec<String>, sections: &mut Vec<String>) {
    match v {
        Value::Array(items) => items.iter().for_each(|i| collect_ld(i, keywords, sections)),
        Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value) {
                    ("keywords", Value::String(s)) => keywords.extend(split(s)),
                    ("keywords", Value::Array(a)) => {
                        keywords.extend(a.iter().filter_map(Value::as_str).map(str::to_string));
                    }
                    ("articleSection", Value::String(s)) => sections.push(s.clone()),
                    ("articleSection", Value::Array(a)) => {
                        sections.extend(a.iter().filter_map(Value::as_str).map(str::to_string));
                    }
                    _ => collect_ld(value, keywords, sections),
                }
            }
        }
        _ => {}
    }
}

static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z]{2,6});").expect("valid")
});

/// Decode HTML entities in one pass (so `&amp;lt;` stays `&lt;`): numeric
/// ones and the common named ones; anything else is left as written.
fn decode_entities(s: &str) -> String {
    ENTITY
        .replace_all(s, |c: &regex::Captures<'_>| {
            let e = &c[1];
            let decoded = if let Some(hex) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = e.strip_prefix('#') {
                dec.parse().ok().and_then(char::from_u32)
            } else {
                match e {
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "nbsp" => Some(' '),
                    _ => None,
                }
            };
            decoded.map_or_else(|| c[0].to_string(), String::from)
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opengraph_jsonld_and_keywords() {
        let html = r#"<html><head>
            <meta property="og:title" content="Hello">
            <meta content="Rust" property="article:tag" />
            <meta property='article:tag' content='Async &amp; Await'>
            <meta property="article:section" content="Programming">
            <meta name="keywords" content="rust, tokio; futures">
            <script type="application/ld+json">
              {"@context":"https://schema.org","@graph":[
                {"@type":"WebPage"},
                {"@type":"Article","keywords":["tokio","Rust"],"articleSection":"Tech"}]}
            </script></head><body>article:tag in the body is ignored</body></html>"#;
        assert_eq!(
            tags(html),
            vec!["Rust", "Async & Await", "tokio", "Programming", "Tech"]
        );
    }

    #[test]
    fn entities_and_control_characters() {
        let html = r#"<meta property="article:tag" content="Don&#8217;t Panic">
            <meta property="article:tag" content="a &amp;lt; b">
            <meta property="article:tag" content="&#x1b;[31mred&#7;">
            <meta property="article:tag" content="&bogus; stays">"#;
        assert_eq!(
            tags(html),
            vec!["Don\u{2019}t Panic", "a &lt; b", "[31mred", "&bogus; stays"]
        );
        let big = format!(
            r#"<script type="application/ld+json">{{"keywords":"x","pad":"{}"}}</script>"#,
            "y".repeat(MAX_JSON_LD)
        );
        assert!(tags(&big).is_empty(), "oversized JSON-LD skipped");
    }

    #[test]
    fn keyword_strings_and_limits() {
        let ld = r#"<script type=application/ld+json>{"keywords":"one, two, 2026"}</script>"#;
        assert_eq!(tags(ld), vec!["one", "two"], "numbers dropped");
        let stuffed: Vec<String> = (0..20).map(|i| format!("word{i}")).collect();
        let seo = format!(r#"<meta name="keywords" content="{}">"#, stuffed.join(","));
        assert!(tags(&seo).is_empty(), "SEO keyword stuffing is ignored");
        let many: String = (0..8)
            .map(|i| format!(r#"<meta property="article:tag" content="t{i}">"#))
            .collect();
        assert_eq!(tags(&many).len(), MAX_TAGS);
        assert!(
            tags("<p>no metadata</p><script type=\"application/ld+json\">not json</script>")
                .is_empty()
        );
    }
}
