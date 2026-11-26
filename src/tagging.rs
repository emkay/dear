//! Tag suggestions: from the feed's own categories and from the user's
//! `[[tags.rules]]`. Plugins can add more through `Plugin::suggest_tags`.
//!
//! Everything here is offline and deterministic. Suggestions are stored for
//! the user to accept or reject; a rule with `accept = true` applies its tag
//! directly.

use anyhow::{Result, anyhow, bail};
use regex::Regex;

use crate::config::{TagRule, Tags};
use crate::keywords;
use crate::model::{Feed, NewEntry, Suggestion, TagSource, tag_name};

struct Rule {
    tag: String,
    pattern: Regex,
    fields: Vec<Field>,
    accept: bool,
}

#[derive(Clone, Copy)]
enum Field {
    Title,
    Content,
    Link,
    Author,
    Feed,
    Category,
}

/// What a rule can look at: an entry about to be stored, or a stored one.
pub struct Subject<'a> {
    pub title: &'a str,
    /// HTML; rules see it as plain text.
    pub content: &'a str,
    pub link: Option<&'a str>,
    pub author: Option<&'a str>,
    pub feed_url: &'a str,
    pub feed_title: &'a str,
    pub categories: &'a [String],
}

impl<'a> Subject<'a> {
    pub fn new(feed: &'a Feed, entry: &'a NewEntry) -> Self {
        Self {
            title: &entry.title,
            content: &entry.content,
            link: entry.link.as_deref(),
            author: entry.author.as_deref(),
            feed_url: &feed.url,
            feed_title: &feed.title,
            categories: &entry.categories,
        }
    }
}

pub struct Tagger {
    categories: bool,
    /// Keyword suggestions per entry; 0 when off.
    max_keywords: usize,
    rules: Vec<Rule>,
}

impl Default for Tagger {
    /// The default config: feed categories and keywords on, no rules.
    fn default() -> Self {
        Self {
            categories: true,
            max_keywords: Tags::default().max_keywords,
            rules: Vec::new(),
        }
    }
}

impl Tagger {
    /// Compile the config. Errors name the offending rule.
    pub fn new(config: &Tags) -> Result<Self> {
        let rules = config
            .rules
            .iter()
            .enumerate()
            .map(|(i, rule)| compile(rule).map_err(|e| anyhow!("tags.rules[{i}]: {e}")))
            .collect::<Result<_>>()?;
        Ok(Self {
            categories: config.categories,
            max_keywords: if config.keywords {
                config.max_keywords
            } else {
                0
            },
            rules,
        })
    }

    /// What `dear retag` recomputes for a stored entry: rule suggestions,
    /// then keywords (given frequencies over `docs` entries).
    pub fn retag_suggestions(
        &self,
        subject: &Subject<'_>,
        df: &std::collections::HashMap<String, u32>,
        docs: u32,
    ) -> Vec<Suggestion> {
        let mut out = self.rule_suggestions(subject);
        if self.max_keywords > 0 {
            let terms = keywords::terms(subject.title, subject.content);
            let lookup = |t: &str| df.get(t).copied().unwrap_or(0);
            for s in self.keyword_suggestions(subject, &terms, lookup, docs) {
                push(&mut out, &s.tag, s.source, false);
            }
        }
        out
    }

    /// Keyword suggestions per entry; 0 when they are off.
    pub fn max_keywords(&self) -> usize {
        self.max_keywords
    }

    /// Keyword suggestions for an entry with `terms`, given document
    /// frequencies. Words in the feed's title are skipped: every post of a
    /// "Rust Blog" mentioning Rust tells you nothing.
    pub fn keyword_suggestions(
        &self,
        subject: &Subject<'_>,
        terms: &[(String, u32)],
        df: impl Fn(&str) -> u32,
        docs: u32,
    ) -> Vec<Suggestion> {
        let exclude: Vec<String> = keywords::words(subject.feed_title).collect();
        keywords::pick(terms, df, docs, &exclude, self.max_keywords)
            .into_iter()
            .map(|tag| Suggestion {
                tag,
                source: TagSource::Keyword,
                accept: false,
            })
            .collect()
    }

    /// Whether `dear retag` has anything to compute.
    pub fn has_work(&self) -> bool {
        !self.rules.is_empty() || self.max_keywords > 0
    }

    /// Suggestions for an entry: its categories (if enabled) and every rule
    /// that matches. Rules win over categories for the same tag, so their
    /// `accept` applies.
    pub fn suggest(&self, subject: &Subject<'_>) -> Vec<Suggestion> {
        let mut out = self.rule_suggestions(subject);
        if self.categories {
            for tag in subject.categories {
                push(&mut out, tag, TagSource::Category, false);
            }
        }
        out
    }

    /// Only the rule suggestions (for `dear retag`).
    pub fn rule_suggestions(&self, subject: &Subject<'_>) -> Vec<Suggestion> {
        let mut out = Vec::new();
        let mut plain: Option<String> = None;
        for rule in &self.rules {
            let hit = rule.fields.iter().any(|field| match field {
                Field::Title => rule.pattern.is_match(subject.title),
                Field::Content => rule
                    .pattern
                    .is_match(plain.get_or_insert_with(|| plain_text(subject.content))),
                Field::Link => subject.link.is_some_and(|l| rule.pattern.is_match(l)),
                Field::Author => subject.author.is_some_and(|a| rule.pattern.is_match(a)),
                Field::Feed => rule.pattern.is_match(subject.feed_url),
                Field::Category => subject.categories.iter().any(|c| rule.pattern.is_match(c)),
            });
            if hit {
                push(&mut out, &rule.tag, TagSource::Rule, rule.accept);
            }
        }
        out
    }
}

fn push(out: &mut Vec<Suggestion>, tag: &str, source: TagSource, accept: bool) {
    if !out.iter().any(|s| s.tag.eq_ignore_ascii_case(tag)) {
        out.push(Suggestion {
            tag: tag.to_string(),
            source,
            accept,
        });
    }
}

fn compile(rule: &TagRule) -> Result<Rule> {
    let Some(tag) = tag_name(&rule.tag) else {
        bail!("tag is empty");
    };
    let pattern = Regex::new(&rule.pattern).map_err(|e| anyhow!("bad pattern: {e}"))?;
    let fields = rule
        .fields
        .iter()
        .map(|f| match f.as_str() {
            "title" => Ok(Field::Title),
            "content" => Ok(Field::Content),
            "link" => Ok(Field::Link),
            "author" => Ok(Field::Author),
            "feed" => Ok(Field::Feed),
            "category" => Ok(Field::Category),
            other => Err(anyhow!(
                "unknown match field {other:?} (use {})",
                TagRule::FIELDS.join(", ")
            )),
        })
        .collect::<Result<Vec<_>>>()?;
    if fields.is_empty() {
        bail!("match is empty");
    }
    Ok(Rule {
        tag,
        pattern,
        fields,
        accept: rule.accept,
    })
}

/// Cheap HTML to text for matching: drop tags, decode the common entities,
/// squeeze whitespace. (The reader uses html2text; this only has to be good
/// enough for patterns.)
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(tag: &str, pattern: &str, fields: &[&str], accept: bool) -> TagRule {
        TagRule {
            tag: tag.into(),
            pattern: pattern.into(),
            fields: fields.iter().map(|f| f.to_string()).collect(),
            accept,
        }
    }

    fn subject<'a>(title: &'a str, content: &'a str, categories: &'a [String]) -> Subject<'a> {
        Subject {
            title,
            content,
            link: Some("https://example.com/post"),
            author: None,
            feed_url: "https://github.com/rust-lang/rust/releases.atom",
            feed_title: "Rust releases",
            categories,
        }
    }

    fn tags(s: &[Suggestion]) -> Vec<(String, &'static str, bool)> {
        s.iter()
            .map(|s| (s.tag.clone(), s.source.as_str(), s.accept))
            .collect()
    }

    #[test]
    fn rules_and_categories() {
        let config = Tags {
            categories: true,
            keywords: false,
            max_keywords: 0,
            rules: vec![
                rule("rust", r"(?i)\brust\b", &["title", "content"], false),
                rule("releases", "/releases", &["feed"], true),
                rule("never", "zzz", &["title"], false),
                rule("Programming", "(?i)code", &["content"], true),
            ],
        };
        let tagger = Tagger::new(&config).unwrap();
        let cats = vec!["Programming".to_string(), "News".to_string()];
        let s = tagger.suggest(&subject("Hello", "<p>Writing <b>Rust</b> code</p>", &cats));
        assert_eq!(
            tags(&s),
            vec![
                ("rust".into(), "rule", false),
                ("releases".into(), "rule", true),
                ("Programming".into(), "rule", true),
                ("News".into(), "category", false),
            ],
            "a rule beats a category for the same tag"
        );

        let off = Tagger::new(&Tags {
            categories: false,
            keywords: false,
            max_keywords: 0,
            rules: vec![],
        })
        .unwrap();
        assert!(off.suggest(&subject("Rust", "", &cats)).is_empty());
    }

    #[test]
    fn content_is_matched_as_text() {
        let tagger = Tagger::new(&Tags {
            categories: false,
            keywords: false,
            max_keywords: 0,
            rules: vec![rule("x", "a & b", &["content"], false)],
        })
        .unwrap();
        assert_eq!(
            tagger.suggest(&subject("", "<i>a</i> &amp; b", &[])).len(),
            1
        );
        // Markup itself isn't matched.
        let href = Tagger::new(&Tags {
            categories: false,
            keywords: false,
            max_keywords: 0,
            rules: vec![rule("x", "href", &["content"], false)],
        })
        .unwrap();
        assert!(
            href.suggest(&subject("", r#"<a href="/x">link</a>"#, &[]))
                .is_empty()
        );
        assert_eq!(plain_text("<p>a&nbsp;b</p>\n<p>c</p>"), "a b c");
    }
}
