//! Tag suggestions: from the feed's own categories, the user's
//! `[[tags.rules]]`, keywords and learned profiles. Plugins can add more
//! through `Plugin::suggest_tags`. `Tagger::finish` then tidies them all:
//! aliases, junk, duplicates and implications.
//!
//! Everything here is offline and deterministic. The database decides which
//! suggestions are applied automatically and which wait for the user (see
//! `db::may_auto`); a rule with `accept = true` applies its tag as accepted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Result, anyhow, bail};
use regex::Regex;

use crate::config::{TagRule, Tags};
use crate::db::Db;
use crate::html::plain_text;
use crate::keywords;
use crate::learn::Model;
use crate::model::{Feed, NewEntry, Suggestion, TagSource, tag_key, tag_name};

/// Categories feeds use for "no category", and other names that say
/// nothing about an entry. Compared by `tag_key`, so plurals ("Posts") are
/// covered too.
const JUNK: &[&str] = &[
    "all",
    "article",
    "blog",
    "default",
    "featured",
    "feed",
    "front page",
    "frontpage",
    "general",
    "home",
    "latest",
    "main",
    "misc",
    "miscellaneous",
    "none",
    "null",
    "other",
    "post",
    "rss",
    "top story",
    "uncategorised",
    "uncategorized",
    "undefined",
    "untagged",
];

/// Longer category or keyword names are sentences, not tags.
const MAX_TAG_CHARS: usize = 40;
const MAX_TAG_WORDS: usize = 4;

struct Rule {
    tag: String,
    pattern: Regex,
    unless: Option<Regex>,
    min: usize,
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
    /// Tags the user already gave the entry (for what they imply).
    pub tags: &'a [String],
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
            tags: &[],
        }
    }
}

/// Tags in use, by the term they'd be as a keyword (see
/// `keywords::term_key`): a keyword naming one scores higher and takes the
/// tag's spelling. Longer names (three words or more) aren't terms, but a
/// keyword that is part of one becomes that tag when the entry has the
/// whole name.
#[derive(Debug, Default)]
pub struct Known {
    terms: HashMap<String, Vec<KnownTag>>,
    /// Names of three words or more, by `term_key`, with the tag.
    long: Vec<(String, String)>,
}

/// A tag a term may name, and how the entry has to write it for that.
#[derive(Debug)]
struct KnownTag {
    tag: String,
    /// Stems are loose ("universities" and "universe" share one), so the
    /// entry's spelling of the term must be this one (by `tag_key`)...
    spelled: String,
    /// ...or, for a name with words a keyword can't have ("The Verge", "AI
    /// Safety", known by the rest), the entry must have the whole name
    /// (its `term_key`).
    whole: Option<String>,
}

impl Known {
    pub fn new() -> Self {
        Self::default()
    }

    /// Know `spelling` (a tag's name, or an alias of it) as naming `tag`.
    fn add(&mut self, spelling: &str, tag: &str) {
        let key = keywords::term_key(spelling);
        if key.is_empty() {
            return;
        }
        if key.split(' ').count() > 2 {
            self.long.push((key.clone(), tag.to_string()));
        } else {
            self.terms.entry(key.clone()).or_default().push(KnownTag {
                tag: tag.to_string(),
                spelled: tag_key(spelling),
                whole: None,
            });
        }
        let kept: Vec<String> = keywords::words(spelling).collect();
        let rest = kept.join(" ");
        if (1..=2).contains(&kept.len()) && rest != key {
            self.terms.entry(rest).or_default().push(KnownTag {
                tag: tag.to_string(),
                spelled: String::new(),
                whole: Some(key),
            });
        }
    }

    /// The tag `term` names in the entry `analysis` is of, if any: one
    /// spelled as the entry spells the term, else one whose whole name the
    /// entry has.
    pub fn tag(&self, term: &str, analysis: &keywords::Analysis) -> Option<&str> {
        let candidates = self.terms.get(term)?;
        let spelled = analysis.surfaces.get(term).map(|s| tag_key(&s.text));
        let exact = candidates
            .iter()
            .find(|k| k.whole.is_none() && spelled.as_deref() == Some(k.spelled.as_str()));
        exact
            .or_else(|| {
                candidates.iter().find(|k| {
                    k.whole
                        .as_ref()
                        .is_some_and(|w| analysis.text.contains(&format!(" {w} ")))
                })
            })
            .map(|k| k.tag.as_str())
    }

    /// The longest tag of three words or more that `term` is part of and
    /// the entry (stemmed `text`, see `Analysis`) contains whole.
    fn longer(&self, term: &str, text: &str) -> Option<&str> {
        let words: Vec<&str> = term.split(' ').collect();
        self.long
            .iter()
            .filter(|(key, _)| {
                let k: Vec<&str> = key.split(' ').collect();
                k.windows(words.len()).any(|w| w == words.as_slice())
                    && text.contains(&format!(" {key} "))
            })
            .max_by_key(|(key, name)| (key.len(), std::cmp::Reverse(name.as_str())))
            .map(|(_, name)| name.as_str())
    }
}

/// What a learned model was built from: the user's tags (by
/// `Db::tag_model_version`) and the entries up to `newest_entry`.
#[derive(Debug, Clone, Copy)]
struct ModelStamp {
    version: i64,
    newest_entry: i64,
}

/// New entries after which the learned model is rebuilt even if no tag
/// changed.
pub(crate) const MODEL_STALE_AFTER: i64 = 50;

pub struct Tagger {
    categories: bool,
    /// Keyword suggestions per entry; 0 when off.
    max_keywords: usize,
    /// Learned suggestions per entry; 0 when off.
    max_learned: usize,
    rules: Vec<Rule>,
    /// `tag_key` of an alias to the tag it stands for.
    aliases: HashMap<String, String>,
    /// `tag_key` of a tag to the tags it implies.
    implies: HashMap<String, Vec<String>>,
    /// `tag_key`s of tags never applied automatically.
    ignore: HashSet<String>,
    /// Learned profiles, and what they were built from.
    model: Mutex<Option<(ModelStamp, Arc<Model>)>>,
}

impl Default for Tagger {
    /// The default config: categories, keywords and learning on, no rules.
    fn default() -> Self {
        Self::new(&Tags::default()).expect("the default config is valid")
    }
}

impl Tagger {
    /// Compile the config. Errors name the offending rule or alias.
    pub fn new(config: &Tags) -> Result<Self> {
        let rules = config
            .rules
            .iter()
            .enumerate()
            .map(|(i, rule)| compile(rule).map_err(|e| anyhow!("tags.rules[{i}]: {e}")))
            .collect::<Result<_>>()?;
        let mut aliases: HashMap<String, String> = HashMap::new();
        for (tag, names) in &config.aliases {
            let Some(tag) = tag_name(tag) else {
                bail!("tags.aliases: empty tag name");
            };
            for name in names {
                let Some(name) = tag_name(name) else { continue };
                let key = tag_key(&name);
                if key == tag_key(&tag) {
                    continue;
                }
                if let Some(other) = aliases.insert(key, tag.clone())
                    && tag_key(&other) != tag_key(&tag)
                {
                    bail!("tags.aliases: {name:?} is an alias of both {other:?} and {tag:?}");
                }
            }
        }
        for tag in aliases.values() {
            if let Some(target) = aliases.get(&tag_key(tag)) {
                bail!("tags.aliases: {tag:?} has aliases but is itself an alias of {target:?}");
            }
        }
        let mut tagger = Self {
            categories: config.categories,
            max_keywords: if config.keywords {
                config.max_keywords
            } else {
                0
            },
            max_learned: if config.learned {
                config.max_learned
            } else {
                0
            },
            rules,
            aliases,
            implies: HashMap::new(),
            ignore: HashSet::new(),
            model: Mutex::new(None),
        };
        // Implications and ignores go by the names aliases lead to.
        for (tag, implied) in &config.implies {
            let Some(tag) = tagger.canonical(tag) else {
                bail!("tags.implies: empty tag name");
            };
            let implied: Vec<String> = implied.iter().filter_map(|t| tagger.canonical(t)).collect();
            tagger
                .implies
                .entry(tag_key(&tag))
                .or_default()
                .extend(implied);
        }
        tagger.ignore = config
            .ignore
            .iter()
            .filter_map(|t| tagger.canonical(t))
            .map(|t| tag_key(&t))
            .collect();
        Ok(tagger)
    }

    /// The tag `raw` stands for: tidied (see `tag_name`), and an alias
    /// replaced by its tag. `None` if nothing is left.
    pub fn canonical(&self, raw: &str) -> Option<String> {
        let name = tag_name(raw)?;
        Some(self.aliases.get(&tag_key(&name)).cloned().unwrap_or(name))
    }

    /// `(alias, tag)` for each alias in the config, to merge tags already
    /// stored under an alias.
    pub fn alias_pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.aliases.iter().map(|(a, t)| (a.as_str(), t.as_str()))
    }

    /// Tags `tag` implies, directly or through others (not `tag` itself).
    pub fn implied(&self, tag: &str) -> Vec<String> {
        let mut seen = vec![tag_key(tag)];
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        let mut queue = vec![tag.to_string()];
        while i < queue.len() {
            for t in self.implies.get(&tag_key(&queue[i])).into_iter().flatten() {
                let key = tag_key(t);
                if !seen.contains(&key) {
                    seen.push(key);
                    out.push(t.clone());
                    queue.push(t.clone());
                }
            }
            i += 1;
        }
        out
    }

    /// Whether `name` says nothing about an entry of the feed titled
    /// `feed_title`: built-in junk, an `ignore`d tag, a number or date, the
    /// feed's own name, or too long to be a tag.
    fn is_junk(&self, name: &str, feed_title: &str) -> bool {
        let key = tag_key(name);
        JUNK.binary_search(&key.as_str()).is_ok()
            || self.ignore.contains(&key)
            || !name.chars().any(char::is_alphabetic)
            || key == tag_key(feed_title.trim())
            || name.chars().count() > MAX_TAG_CHARS
            || name.split_whitespace().count() > MAX_TAG_WORDS
    }

    /// Tidy an entry's suggestions before storing them: aliases replaced,
    /// junk dropped (except from rules, which the user wrote), duplicates
    /// merged (an `accept` wins), keywords dropped that are part of another
    /// of the entry's tags ("grand theft" beside "Grand Theft Auto",
    /// "union" beside "unions"), and implied tags added (source `Implied`)
    /// for them and for the tags the user already gave the entry (`kept`).
    /// An implied tag is accepted when what implies it is.
    pub fn finish(
        &self,
        feed_title: &str,
        suggestions: Vec<Suggestion>,
        kept: &[String],
    ) -> Vec<Suggestion> {
        let mut out: Vec<Suggestion> = Vec::new();
        let add = |out: &mut Vec<Suggestion>, s: Suggestion| match out
            .iter_mut()
            .find(|x| tag_key(&x.tag) == tag_key(&s.tag))
        {
            Some(x) if s.accept && !x.accept => *x = s,
            Some(_) => {}
            None => out.push(s),
        };
        for s in suggestions {
            let Some(tag) = self.canonical(&s.tag) else {
                continue;
            };
            let trusted = matches!(s.source, TagSource::Rule | TagSource::User);
            if !trusted && self.is_junk(&tag, feed_title) {
                continue;
            }
            add(&mut out, Suggestion { tag, ..s });
        }
        let others: Vec<Vec<String>> = out
            .iter()
            .filter(|s| s.source != TagSource::Keyword)
            .map(|s| stems(&s.tag))
            .collect();
        out.retain(|s| {
            let words = stems(&s.tag);
            s.source != TagSource::Keyword
                || !others
                    .iter()
                    .any(|o| o.windows(words.len()).any(|w| w == words.as_slice()))
        });
        let mut implied = Vec::new();
        for s in &out {
            implied.extend(self.implied(&s.tag).into_iter().map(|t| (t, s.accept)));
        }
        for tag in kept {
            implied.extend(self.implied(tag).into_iter().map(|t| (t, false)));
        }
        for (tag, accept) in implied {
            add(
                &mut out,
                Suggestion {
                    tag,
                    source: TagSource::Implied,
                    accept,
                },
            );
        }
        out
    }

    /// `Known` from the names of every stored tag, plus the config's
    /// aliases (a keyword "js" names the tag "javascript").
    pub fn known(&self, tag_names: &[String]) -> Known {
        let mut known = Known::new();
        for name in tag_names {
            let name = self.canonical(name).unwrap_or_else(|| name.clone());
            known.add(&name, &name);
        }
        for (alias, tag) in &self.aliases {
            known.add(alias, tag);
        }
        known
    }

    /// What `dear retag` recomputes for a stored entry: categories (from
    /// the ones stored), rules, keywords and learned tags (given
    /// frequencies over `docs` entries, and the learned `model`), finished.
    #[allow(clippy::too_many_arguments)]
    pub fn retag_suggestions(
        &self,
        subject: &Subject<'_>,
        df: &HashMap<String, u32>,
        docs: u32,
        model: &Model,
        known: &Known,
        boilerplate: &dyn Fn(&str) -> bool,
    ) -> Vec<Suggestion> {
        let mut out = self.suggest(subject);
        if self.uses_terms() {
            let analysis = keywords::analyze(subject.title, subject.content);
            let lookup = |t: &str| df.get(t).copied().unwrap_or(0);
            out.extend(self.keyword_suggestions(
                subject,
                &analysis,
                lookup,
                docs,
                known,
                boilerplate,
            ));
            out.extend(self.learned_suggestions(model, &analysis.terms, lookup, docs));
        }
        self.finish(subject.feed_title, out, subject.tags)
    }

    /// Keyword suggestions per entry; 0 when they are off.
    pub fn max_keywords(&self) -> usize {
        self.max_keywords
    }

    /// Learned suggestions per entry; 0 when they are off.
    pub fn max_learned(&self) -> usize {
        self.max_learned
    }

    /// Whether word counts are needed (keywords or learned suggestions).
    pub fn uses_terms(&self) -> bool {
        self.max_keywords > 0 || self.max_learned > 0
    }

    /// Keyword suggestions for an entry with `terms`, given document
    /// frequencies: the best-ranked terms (see `keywords::rank`), without
    /// two sharing a word (a phrase beats its words when it ranks higher),
    /// spelled as the tag they name, else as the entry writes them. Names
    /// ("Tokio") rank a little higher. A keyword that is part of a longer
    /// tag in use ("grand theft") is that tag when the entry contains the
    /// whole name ("Grand Theft Auto VI"). Words in the feed's title are
    /// skipped (every post of a "Rust Blog" mentioning Rust tells you
    /// nothing), and so is the feed's `boilerplate`: words in most of its
    /// entries, like a sign-off or a sponsor.
    pub fn keyword_suggestions(
        &self,
        subject: &Subject<'_>,
        analysis: &keywords::Analysis,
        df: impl Fn(&str) -> u32,
        docs: u32,
        known: &Known,
        boilerplate: &dyn Fn(&str) -> bool,
    ) -> Vec<Suggestion> {
        if self.max_keywords == 0 {
            return Vec::new();
        }
        let spellings = &analysis.surfaces;
        let exclude: Vec<String> = keywords::words(subject.feed_title).collect();
        let ranked = keywords::rank(
            &analysis.terms,
            df,
            docs,
            &exclude,
            |t| known.tag(t, analysis).is_some(),
            |t| {
                if spellings.get(t).is_some_and(|s| s.name) {
                    1.5
                } else {
                    1.0
                }
            },
        );
        let mut used: Vec<&str> = Vec::new();
        let mut out: Vec<Suggestion> = Vec::new();
        for term in &ranked {
            if out.len() == self.max_keywords {
                break;
            }
            if term.split(' ').any(|w| used.contains(&w)) {
                continue;
            }
            let tag = known
                .tag(term, analysis)
                .or_else(|| known.longer(term, &analysis.text))
                .or_else(|| spellings.get(term).map(|s| s.text.as_str()))
                .unwrap_or(term)
                .to_string();
            if boilerplate(&tag) || out.iter().any(|s| s.tag == tag) {
                continue;
            }
            used.extend(term.split(' '));
            out.push(Suggestion {
                tag,
                source: TagSource::Keyword,
                accept: false,
            });
        }
        out
    }

    /// The learned model, rebuilt from `db` when the user's tags changed
    /// since it was last built, or `MODEL_STALE_AFTER` entries arrived
    /// (entries of tagged feeds are examples too). Cheap to call otherwise.
    pub fn model(&self, db: &Db) -> Result<Arc<Model>> {
        let now = ModelStamp {
            version: db.tag_model_version()?,
            newest_entry: db.newest_entry_id()?,
        };
        let mut cache = self.model.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((built, model)) = cache.as_ref()
            && built.version == now.version
            && now.newest_entry - built.newest_entry < MODEL_STALE_AFTER
        {
            return Ok(Arc::clone(model));
        }
        let model = Arc::new(Model::from_db(db)?);
        *cache = Some((now, Arc::clone(&model)));
        Ok(model)
    }

    /// Learned suggestions for an entry with `terms`.
    pub fn learned_suggestions(
        &self,
        model: &Model,
        terms: &[(String, u32)],
        df: impl Fn(&str) -> u32,
        docs: u32,
    ) -> Vec<Suggestion> {
        if self.max_learned == 0 || model.is_empty() {
            return Vec::new();
        }
        let v = keywords::vector(terms, df, docs);
        model
            .suggest(&v, self.max_learned)
            .into_iter()
            .map(|(tag, _)| Suggestion {
                tag,
                source: TagSource::Learned,
                accept: false,
            })
            .collect()
    }

    /// Suggestions for an entry: its categories (if enabled) and every rule
    /// that matches. Rules win over categories for the same tag, so their
    /// `accept` applies. Not finished (see `finish`).
    pub fn suggest(&self, subject: &Subject<'_>) -> Vec<Suggestion> {
        let mut out = self.rule_suggestions(subject);
        if self.categories {
            for tag in subject.categories {
                push(&mut out, tag, TagSource::Category, false);
            }
        }
        out
    }

    /// Only the rule suggestions.
    pub fn rule_suggestions(&self, subject: &Subject<'_>) -> Vec<Suggestion> {
        let mut out = Vec::new();
        let plain = std::cell::OnceCell::new();
        for rule in &self.rules {
            let mut texts: Vec<&str> = Vec::new();
            for field in &rule.fields {
                match field {
                    Field::Title => texts.push(subject.title),
                    Field::Content => {
                        texts.push(plain.get_or_init(|| plain_text(subject.content)));
                    }
                    Field::Link => texts.extend(subject.link),
                    Field::Author => texts.extend(subject.author),
                    Field::Feed => texts.push(subject.feed_url),
                    Field::Category => texts.extend(subject.categories.iter().map(String::as_str)),
                }
            }
            let mut found = 0;
            for text in &texts {
                found += rule.pattern.find_iter(text).take(rule.min - found).count();
                if found >= rule.min {
                    break;
                }
            }
            let blocked = || {
                rule.unless
                    .as_ref()
                    .is_some_and(|u| texts.iter().any(|t| u.is_match(t)))
            };
            if found >= rule.min && !blocked() {
                push(&mut out, &rule.tag, TagSource::Rule, rule.accept);
            }
        }
        out
    }
}

/// A tag name's words, stemmed.
fn stems(tag: &str) -> Vec<String> {
    keywords::term_key(tag)
        .split(' ')
        .map(str::to_string)
        .collect()
}

/// A proposed `[tags.implies]` or `[tags.aliases]` entry (see `propose`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    /// `tag` is (almost) always with `implies`: on `both` of its `entries`.
    Implies {
        tag: String,
        implies: String,
        both: i64,
        entries: i64,
    },
    /// Two tags on exactly the same `entries`: maybe one name for one thing.
    Alias { a: String, b: String, entries: i64 },
}

/// Entries a tag needs before dear proposes what it implies.
pub const PROPOSE_MIN_ENTRIES: i64 = 5;
/// Share of a tag's entries that must have the other tag too.
const PROPOSE_SHARE: f64 = 0.9;

impl Tagger {
    /// Proposals from how tags occur together (`Db::tag_pairs`): `a`
    /// implies `b` when at least 90% of `a`'s entries have `b`, and those
    /// come from at least two feeds (one feed with both tags says nothing
    /// about the tags). Tags on exactly the same entries are proposed as
    /// aliases instead. Pairs the config already covers are left out.
    pub fn propose(&self, pairs: &[crate::db::TagPair]) -> Vec<Proposal> {
        let mut out = Vec::new();
        for p in pairs {
            let (a, b) = (
                self.canonical(&p.a).unwrap_or_else(|| p.a.clone()),
                self.canonical(&p.b).unwrap_or_else(|| p.b.clone()),
            );
            if tag_key(&a) == tag_key(&b)
                || p.a_entries < PROPOSE_MIN_ENTRIES
                || p.feeds < 2
                || (p.both as f64) < PROPOSE_SHARE * p.a_entries as f64
            {
                continue;
            }
            let implied =
                |x: &str, y: &str| self.implied(x).iter().any(|t| tag_key(t) == tag_key(y));
            if p.both == p.a_entries && p.both == p.b_entries {
                // Each pair shows up both ways; propose it once.
                if a.to_lowercase() < b.to_lowercase() && !implied(&a, &b) && !implied(&b, &a) {
                    out.push(Proposal::Alias {
                        a,
                        b,
                        entries: p.both,
                    });
                }
            } else if !implied(&a, &b) {
                out.push(Proposal::Implies {
                    tag: a,
                    implies: b,
                    both: p.both,
                    entries: p.a_entries,
                });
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

/// A regex matching any of `words` as whole words or phrases, ignoring
/// case and how the words of a phrase are spaced.
fn words_pattern(words: &[String]) -> Result<String> {
    let alternatives: Vec<String> = words
        .iter()
        .map(|w| w.split_whitespace().map(regex::escape).collect::<Vec<_>>())
        .filter(|parts| !parts.is_empty())
        .map(|parts| {
            let joined = parts.join(r"\s+");
            // `\b` only where the word starts or ends with a word character
            // ("C++" ends with `+`).
            let first = parts[0].chars().next().is_some_and(char::is_alphanumeric);
            let last = parts[parts.len() - 1]
                .chars()
                .last()
                .is_some_and(char::is_alphanumeric);
            format!(
                "{}{joined}{}",
                if first { r"\b" } else { "" },
                if last { r"\b" } else { "" }
            )
        })
        .collect();
    if alternatives.is_empty() {
        bail!("words is empty");
    }
    Ok(format!("(?i)(?:{})", alternatives.join("|")))
}

fn compile(rule: &TagRule) -> Result<Rule> {
    let Some(tag) = tag_name(&rule.tag) else {
        bail!("tag is empty");
    };
    let source = match (&rule.pattern, rule.words.is_empty()) {
        (Some(p), true) => p.clone(),
        (None, false) => words_pattern(&rule.words)?,
        (Some(_), false) => bail!("give pattern or words, not both"),
        (None, true) => bail!("give a pattern or words"),
    };
    let pattern = Regex::new(&source).map_err(|e| anyhow!("bad pattern: {e}"))?;
    let unless = rule
        .unless
        .as_deref()
        .map(Regex::new)
        .transpose()
        .map_err(|e| anyhow!("bad unless: {e}"))?;
    if rule.min == 0 {
        bail!("min must be at least 1");
    }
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
        unless,
        min: rule.min,
        fields,
        accept: rule.accept,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(tag: &str, pattern: &str, fields: &[&str], accept: bool) -> TagRule {
        TagRule {
            fields: fields.iter().map(|f| f.to_string()).collect(),
            accept,
            ..TagRule::new(tag, pattern)
        }
    }

    /// Only rules (no categories, keywords or learning).
    fn rules_only(rules: Vec<TagRule>) -> Tags {
        Tags {
            categories: false,
            keywords: false,
            learned: false,
            rules,
            ..Tags::default()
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
            tags: &[],
        }
    }

    fn tags(s: &[Suggestion]) -> Vec<(String, &'static str, bool)> {
        s.iter()
            .map(|s| (s.tag.clone(), s.source.as_str(), s.accept))
            .collect()
    }

    fn names(s: &[Suggestion]) -> Vec<&str> {
        s.iter().map(|s| s.tag.as_str()).collect()
    }

    fn suggestion(tag: &str, source: TagSource) -> Suggestion {
        Suggestion {
            tag: tag.into(),
            source,
            accept: false,
        }
    }

    #[test]
    fn junk_is_sorted() {
        assert!(JUNK.windows(2).all(|w| w[0] < w[1]), "keep JUNK sorted");
        assert!(JUNK.iter().all(|w| tag_key(w) == *w));
    }

    #[test]
    fn rules_and_categories() {
        let config = Tags {
            categories: true,
            ..rules_only(vec![
                rule("rust", r"(?i)\brust\b", &["title", "content"], false),
                rule("releases", "/releases", &["feed"], true),
                rule("never", "zzz", &["title"], false),
                rule("Programming", "(?i)code", &["content"], true),
            ])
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

        let off = Tagger::new(&rules_only(vec![])).unwrap();
        assert!(off.suggest(&subject("Rust", "", &cats)).is_empty());
    }

    #[test]
    fn content_is_matched_as_text() {
        let tagger =
            Tagger::new(&rules_only(vec![rule("x", "a & b", &["content"], false)])).unwrap();
        assert_eq!(
            tagger.suggest(&subject("", "<i>a</i> &amp; b", &[])).len(),
            1
        );
        // Markup itself isn't matched.
        let href = Tagger::new(&rules_only(vec![rule("x", "href", &["content"], false)])).unwrap();
        assert!(
            href.suggest(&subject("", r#"<a href="/x">link</a>"#, &[]))
                .is_empty()
        );
        assert_eq!(plain_text("<p>a&nbsp;b</p>\n<p>c</p>"), "a b c");
    }

    #[test]
    fn rules_with_words_min_and_unless() {
        let words = |list: &[&str]| TagRule {
            pattern: None,
            words: list.iter().map(|w| w.to_string()).collect(),
            ..TagRule::new("t", "")
        };
        let tagger = |r: TagRule| Tagger::new(&rules_only(vec![r])).unwrap();
        let hit =
            |t: &Tagger, title: &str, body: &str| !t.suggest(&subject(title, body, &[])).is_empty();

        let async_rt = tagger(words(&["tokio", "async std"]));
        assert!(hit(&async_rt, "Tokio 2", ""));
        assert!(
            hit(&async_rt, "", "<p>moving to async\n std</p>"),
            "phrases, any spacing"
        );
        assert!(!hit(&async_rt, "tokiosaurus", ""), "whole words");
        let cpp = tagger(words(&["C++"]));
        assert!(hit(&cpp, "Modern C++ tricks", ""));
        assert!(!hit(&cpp, "C+", ""));

        let twice = tagger(TagRule {
            min: 2,
            ..words(&["rust"])
        });
        assert!(!hit(&twice, "Rust", "<p>about crabs</p>"));
        assert!(
            hit(&twice, "Rust", "<p>more rust</p>"),
            "counted over all fields"
        );

        let not_games = tagger(TagRule {
            unless: Some("(?i)video game".into()),
            ..words(&["rust"])
        });
        assert!(hit(&not_games, "Rust 2.0", ""));
        assert!(!hit(&not_games, "Rust, the video game", ""));

        for (bad, why) in [
            (
                TagRule {
                    pattern: None,
                    ..TagRule::new("t", "")
                },
                "a pattern or words",
            ),
            (
                TagRule {
                    words: vec!["x".into()],
                    ..TagRule::new("t", "x")
                },
                "not both",
            ),
            (
                TagRule {
                    min: 0,
                    ..TagRule::new("t", "x")
                },
                "min",
            ),
            (
                TagRule {
                    unless: Some("(".into()),
                    ..TagRule::new("t", "x")
                },
                "bad unless",
            ),
        ] {
            let err = Tagger::new(&rules_only(vec![bad])).err().unwrap();
            assert!(format!("{err:#}").contains(why), "{err:#}");
        }
    }

    fn aliases(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    use std::collections::BTreeMap;

    #[test]
    fn finishing_applies_aliases_junk_and_implications() {
        let tagger = Tagger::new(&Tags {
            aliases: aliases(&[("javascript", &["JS", "ecmascript"])]),
            implies: aliases(&[("tokio", &["rust", "async"]), ("async", &["concurrency"])]),
            ignore: vec!["sponsored".into()],
            ..Tags::default()
        })
        .unwrap();
        let s = tagger.finish(
            "The Weekly",
            vec![
                suggestion("js", TagSource::Category),
                suggestion("JavaScript", TagSource::Keyword), // the same tag
                suggestion("Uncategorized", TagSource::Category),
                suggestion("Posts", TagSource::Page), // junk, as a plural
                suggestion("Sponsored", TagSource::Page),
                suggestion("the weekly", TagSource::Category), // the feed's name
                suggestion("2024", TagSource::Category),
                suggestion("a b c d e", TagSource::Category),
                Suggestion {
                    accept: true,
                    ..suggestion("tokio", TagSource::Rule)
                },
                suggestion("misc", TagSource::Rule), // rules are the user's
                suggestion("Grand Theft Auto", TagSource::Category),
                suggestion("grand theft", TagSource::Keyword), // part of it
                suggestion("autos", TagSource::Keyword),       // "auto", stemmed
                suggestion("theft ring", TagSource::Keyword),  // not part of it
            ],
            &["Async".into(), "kubernetes".into()], // the user's own
        );
        assert_eq!(
            tags(&s),
            vec![
                ("javascript".into(), "category", false),
                ("tokio".into(), "rule", true),
                ("misc".into(), "rule", false),
                ("Grand Theft Auto".into(), "category", false),
                ("theft ring".into(), "keyword", false),
                ("rust".into(), "implied", true),
                ("async".into(), "implied", true),
                ("concurrency".into(), "implied", true),
            ],
            "implied tags have their own source; the user's async adds nothing new"
        );
        let mine = tagger.finish("t", vec![], &["Async".into()]);
        assert_eq!(tags(&mine), vec![("concurrency".into(), "implied", false)]);
        assert_eq!(
            tagger.canonical(" #Ecmascript ").as_deref(),
            Some("javascript")
        );
        assert_eq!(
            tagger.implied("Tokio"),
            vec!["rust", "async", "concurrency"]
        );
        assert!(tagger.implied("rust").is_empty());

        // Implications go by the tag an alias names, and loops end.
        let looped = Tagger::new(&Tags {
            aliases: aliases(&[("rust", &["rustlang"])]),
            implies: aliases(&[("rustlang", &["systems"]), ("systems", &["rust"])]),
            ..Tags::default()
        })
        .unwrap();
        assert_eq!(looped.implied("rust"), vec!["systems"]);
    }

    #[test]
    fn bad_aliases() {
        let err = |a: &[(&str, &[&str])]| {
            Tagger::new(&Tags {
                aliases: aliases(a),
                ..Tags::default()
            })
            .err()
            .map(|e| e.to_string())
        };
        assert!(
            err(&[("a", &["x"]), ("b", &["X"])])
                .unwrap()
                .contains("both")
        );
        assert!(
            err(&[("a", &["b"]), ("b", &["c"])])
                .unwrap()
                .contains("itself an alias")
        );
        assert_eq!(
            err(&[("rust", &["Rust", "rust-lang"])]),
            None,
            "own name is ignored"
        );
    }

    #[test]
    fn known_tags() {
        let tagger = Tagger::new(&Tags {
            aliases: aliases(&[("kubernetes", &["k8s"])]),
            ..Tags::default()
        })
        .unwrap();
        let known = tagger.known(&[
            "Machine Learning".into(),
            "rust".into(),
            "Universe".into(),
            "The Verge".into(),
            "AI Safety".into(),
            "a very long tag".into(),
        ]);
        let tag = |title: &str, body: &str, term: &str| {
            known
                .tag(term, &keywords::analyze(title, body))
                .map(str::to_string)
        };
        assert_eq!(
            tag("", "<p>machine-learning</p>", "machin learn").as_deref(),
            Some("Machine Learning")
        );
        assert_eq!(
            tag("K8s clusters", "", "k8s").as_deref(),
            Some("kubernetes")
        );
        assert_eq!(tag("Rust", "", "rust").as_deref(), Some("rust"));
        // A stem shared with another word isn't the tag.
        assert_eq!(tag("Universes", "", "univers").as_deref(), Some("Universe"));
        assert_eq!(tag("Universities", "", "univers"), None);
        // Names a keyword can't spell whole, when the entry has them.
        assert_eq!(
            tag("The Verge reports", "", "verg").as_deref(),
            Some("The Verge")
        );
        assert_eq!(tag("A grassy verge", "", "verg"), None);
        assert_eq!(
            tag("AI safety now", "", "safeti").as_deref(),
            Some("AI Safety")
        );
        assert_eq!(tag("Car safety", "", "safeti"), None);
        // A tag spelled as the keyword beats one it is part of.
        let both = tagger.known(&["GTA VI".into(), "gta".into()]);
        let a = keywords::analyze("GTA VI memes", "<p>GTA fans love GTA</p>");
        assert_eq!(both.tag("gta", &a), Some("gta"));
        assert_eq!(
            known.long,
            vec![("a veri long tag".into(), "a very long tag".into())]
        );
    }

    /// A corpus where everything but `words` is common.
    fn df_for<'a>(rare: &'a [&'a str]) -> impl Fn(&str) -> u32 + 'a {
        move |t: &str| if rare.contains(&t) { 3 } else { 90 }
    }

    #[test]
    fn keyword_phrases_names_and_spelling() {
        let tagger = Tagger::default();
        let title = "Pattern matching in practice";
        let body = "<p>We use pattern matching a lot. Pattern matching beats \
                    if chains.</p><p>The Linux Foundation said so. Ask the Linux \
                    Foundation.</p><p>Also Kubernetes and kubernetes.</p>";
        let s = subject(title, body, &[]);
        let terms = keywords::analyze(title, body);
        let rare = [
            "pattern match",
            "pattern",
            "match",
            "linux foundat",
            "linux",
            "foundat",
        ];
        let none: &dyn Fn(&str) -> bool = &|_| false;
        let got = tagger.keyword_suggestions(&s, &terms, df_for(&rare), 100, &Known::new(), none);
        assert_eq!(
            names(&got),
            vec!["pattern matching", "Linux Foundation"],
            "phrases beat their words, names keep their capitals"
        );

        // A known tag takes its own spelling and ranks first.
        let known = tagger.known(&["Kubernetes".into(), "K8s".into()]);
        let rare = ["pattern match", "kubernet"];
        let got = tagger.keyword_suggestions(&s, &terms, df_for(&rare), 100, &known, none);
        assert!(names(&got).contains(&"Kubernetes"), "{got:?}");

        // Part of a longer tag in use is that tag, if the entry has all of it.
        let known = tagger.known(&[
            "Pattern Matching Rules".into(),
            "Linux Foundation Hub".into(),
        ]);
        let rare = ["pattern match", "linux foundat"];
        let got = tagger.keyword_suggestions(&s, &terms, df_for(&rare), 100, &known, none);
        assert_eq!(
            names(&got),
            vec!["pattern matching", "Linux Foundation"],
            "not in the text"
        );
        let body = format!("{body}<p>pattern matching rules!</p>");
        let s2 = subject(title, &body, &[]);
        let terms2 = keywords::analyze(title, &body);
        let got = tagger.keyword_suggestions(&s2, &terms2, df_for(&rare), 100, &known, none);
        assert_eq!(names(&got)[0], "Pattern Matching Rules");
        let known = tagger.known(&["Kubernetes".into()]);

        // The feed's boilerplate is skipped.
        let boiler: &dyn Fn(&str) -> bool = &|t| t == "pattern matching";
        let got = tagger.keyword_suggestions(&s, &terms, df_for(&rare), 100, &known, boiler);
        assert!(!names(&got).contains(&"pattern matching"), "{got:?}");
    }

    #[test]
    fn proposals() {
        use crate::db::TagPair;
        let pair = |a: &str, b: &str, na, nb, both, feeds| TagPair {
            a: a.into(),
            b: b.into(),
            a_entries: na,
            b_entries: nb,
            both,
            feeds,
        };
        let tagger = Tagger::new(&Tags {
            implies: aliases(&[("serde", &["rust"])]),
            ..Tags::default()
        })
        .unwrap();
        let got = tagger.propose(&[
            pair("tokio", "rust", 10, 40, 10, 3),
            pair("rust", "tokio", 40, 10, 10, 3), // rust doesn't imply tokio
            pair("axum", "rust", 5, 40, 4, 2),    // 80%: not enough
            pair("ml", "machine learning", 6, 6, 6, 2),
            pair("machine learning", "ml", 6, 6, 6, 2),
            pair("serde", "rust", 9, 40, 9, 3), // already configured
            pair("Tech", "Programming", 50, 50, 50, 1), // one feed
            pair("few", "rust", 4, 40, 4, 2),
        ]);
        assert_eq!(
            got,
            vec![
                Proposal::Implies {
                    tag: "tokio".into(),
                    implies: "rust".into(),
                    both: 10,
                    entries: 10
                },
                Proposal::Alias {
                    a: "machine learning".into(),
                    b: "ml".into(),
                    entries: 6
                },
            ]
        );
    }
}
