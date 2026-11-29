//! Keyword tag suggestions: words and two-word phrases that are frequent in
//! an entry but rare across the user's own stored entries (TF-IDF), after
//! dropping common English words. Words are stemmed (Snowball English), and
//! words in the title, headings, emphasis, links and the first paragraph
//! count more. Offline, English only.

use std::collections::HashMap;
use std::sync::LazyLock;

use rust_stemmers::{Algorithm, Stemmer};

/// No keyword suggestions until this many entries have been counted:
/// "rare across your entries" means nothing with only a handful.
pub const MIN_DOCS: u32 = 20;
/// Bumped whenever `terms` changes what it counts, so stored document
/// frequencies are recounted (see `Db::open`).
pub const VERSION: i64 = 2;

/// What one occurrence of a word counts for: in the body, in a heading,
/// emphasis, link text or the first paragraph (half again), and in the
/// title (three times). Halves are avoided by counting in twos.
const BODY_WEIGHT: u32 = 2;
const STRONG_WEIGHT: u32 = 3;
const TITLE_WEIGHT: u32 = 6;
/// A keyword must count at least this much in its entry: twice in the
/// body, or once in the title.
pub const MIN_COUNT: u32 = 2 * BODY_WEIGHT;
/// The first paragraph ends here at the latest (in characters of text).
const LEAD_CHARS: usize = 400;

static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));

/// One word of text, as written.
#[derive(Debug, Clone, PartialEq)]
struct Token {
    surface: String,
    /// First word of a sentence (so its capital letter says nothing).
    sentence_start: bool,
}

/// A run of text with one weight. `None` marks a break: a phrase can't
/// span it (punctuation, a stop word or a too-short word).
#[derive(Debug, Default)]
struct Segment {
    weight: u32,
    /// In the title (written in title case, so capitals say nothing).
    title: bool,
    tokens: Vec<Option<Token>>,
}

/// Word counts for an entry, weighted by where they are: stems of the
/// title's and body's words, without stop words, numbers or very short
/// words, plus two-word phrases ("pattern match") that occur at least twice
/// or in the title.
pub fn terms(title: &str, html: &str) -> Vec<(String, u32)> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    // Weighted count, and whether it's in the title or more than once.
    let mut phrases: HashMap<String, (u32, bool)> = HashMap::new();
    for seg in segments(title, html) {
        let mut prev: Option<String> = None;
        for token in &seg.tokens {
            let Some(token) = token else {
                prev = None;
                continue;
            };
            let stem = stem(&token.surface);
            *counts.entry(stem.clone()).or_default() += seg.weight;
            if let Some(p) = &prev {
                let (n, keep) = phrases.entry(format!("{p} {stem}")).or_default();
                *keep |= seg.title || *n > 0;
                *n += seg.weight;
            }
            prev = Some(stem);
        }
    }
    counts.extend(
        phrases
            .into_iter()
            .filter(|(_, (_, keep))| *keep)
            .map(|(p, (n, _))| (p, n)),
    );
    let mut terms: Vec<(String, u32)> = counts.into_iter().collect();
    // Keep the most frequent terms: plenty for keywords and similarity,
    // and an adversarial entry can't produce millions of terms.
    if terms.len() > MAX_TERMS {
        terms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        terms.truncate(MAX_TERMS);
    }
    terms.sort();
    terms
}

const PHRASE_BOOST: f64 = 1.5;

/// Terms counted per entry.
pub const MAX_TERMS: usize = 300;

/// How a term is written in an entry: its most common spelling, and
/// whether it reads as a name (capitalized everywhere in the body, at least
/// once mid-sentence: "Tokio", "Linux Foundation", "API").
#[derive(Debug, Clone, PartialEq)]
pub struct Surface {
    pub text: String,
    pub name: bool,
}

/// Spellings of an entry's terms (keys as in `terms`).
pub fn surfaces(title: &str, html: &str) -> HashMap<String, Surface> {
    #[derive(Default)]
    struct Seen {
        spellings: HashMap<String, u32>,
        /// Body occurrences: all capitalized, and any mid-sentence.
        capitalized: bool,
        body: bool,
        mid: bool,
    }
    let mut seen: HashMap<String, Seen> = HashMap::new();
    let mut note = |key: String, text: String, title: bool, caps: bool, start: bool| {
        let s = seen.entry(key).or_insert_with(|| Seen {
            capitalized: true,
            ..Seen::default()
        });
        *s.spellings.entry(text).or_default() += 1;
        if !title {
            s.body = true;
            s.capitalized &= caps;
            s.mid |= !start;
        }
    };
    let capital = |w: &str| w.chars().next().is_some_and(char::is_uppercase);
    for seg in segments(title, html) {
        let mut prev: Option<&Token> = None;
        for token in &seg.tokens {
            let Some(token) = token else {
                prev = None;
                continue;
            };
            let caps = capital(&token.surface);
            note(
                stem(&token.surface),
                token.surface.clone(),
                seg.title,
                caps,
                token.sentence_start,
            );
            if let Some(p) = prev {
                note(
                    format!("{} {}", stem(&p.surface), stem(&token.surface)),
                    format!("{} {}", p.surface, token.surface),
                    seg.title,
                    caps && capital(&p.surface),
                    p.sentence_start,
                );
            }
            prev = Some(token);
        }
    }
    seen.into_iter()
        .map(|(key, s)| {
            let name = s.body && s.capitalized && s.mid;
            // Spellings fold by case unless it's a name; the most common
            // wins, then the shortest, then the first alphabetically.
            let mut folded: HashMap<String, u32> = HashMap::new();
            for (text, n) in s.spellings {
                let text = if name { text } else { text.to_lowercase() };
                *folded.entry(text).or_default() += n;
            }
            let text = folded
                .into_iter()
                .max_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| b.0.len().cmp(&a.0.len()))
                        .then_with(|| b.0.cmp(&a.0))
                })
                .map(|(t, _)| t)
                .unwrap_or_default();
            (key, Surface { text, name })
        })
        .collect()
}

/// Stem of one word, lowercased.
pub fn stem(word: &str) -> String {
    STEMMER.stem(&word.to_lowercase()).into_owned()
}

/// The key a tag name has among terms: its words stemmed ("Machine
/// Learning" and "machine-learning" both give "machin learn"). Only
/// one- and two-word names can match a term.
pub fn term_key(name: &str) -> String {
    name.split(|c: char| !(c.is_alphanumeric() || c == '+' || c == '#'))
        .filter(|w| !w.is_empty())
        .map(stem)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Candidate words in `text`, lowercased and stemmed (e.g. a feed title's,
/// to leave out of its keywords).
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    tokens(text, false)
        .into_iter()
        .flatten()
        .map(|t| stem(&t.surface))
}

/// Split the title and HTML body into weighted segments.
fn segments(title: &str, html: &str) -> Vec<Segment> {
    let mut out = vec![Segment {
        weight: TITLE_WEIGHT,
        title: true,
        tokens: tokens(title, true),
    }];
    for (text, weight) in weighted_text(html) {
        out.push(Segment {
            weight,
            title: false,
            tokens: tokens(&text, true),
        });
    }
    out
}

/// Words of `text`, with `None` for breaks. Sentence starts are marked when
/// `sentences` (for proper-name detection).
fn tokens(text: &str, sentences: bool) -> Vec<Option<Token>> {
    let mut out = Vec::new();
    let mut start = true;
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut Vec<Option<Token>>, start: &mut bool| {
        if word.is_empty() {
            return;
        }
        // "Tokio's" is "Tokio"; other apostrophes are part of the word.
        let w = word
            .trim_end_matches(['\'', '’'])
            .trim_end_matches("'s")
            .trim_end_matches("’s")
            .trim_matches(|c| c == '+' || c == '#' || c == '\'' || c == '’');
        let lower = w.to_lowercase();
        let ok = (3..=30).contains(&w.chars().count())
            && !w.chars().all(|c| c.is_ascii_digit())
            && !lower.contains(['\'', '’'])
            && !is_stop_word(&lower);
        out.push(ok.then(|| Token {
            surface: w.to_string(),
            sentence_start: sentences && *start,
        }));
        *start = false;
        word.clear();
    };
    for c in text.chars() {
        if c.is_alphanumeric() || matches!(c, '+' | '#' | '\'' | '’') {
            word.push(c);
            continue;
        }
        flush(&mut word, &mut out, &mut start);
        // "machine-learning" is a phrase like "machine learning".
        if !c.is_whitespace() && c != '-' {
            // Punctuation breaks phrases; some of it ends sentences.
            out.push(None);
            if matches!(c, '.' | '!' | '?' | ':' | '…' | '"' | '“' | '”') {
                start = true;
            }
        }
    }
    flush(&mut word, &mut out, &mut start);
    out
}

/// HTML as runs of text with their weight: headings, emphasis, links and
/// the first paragraph weigh more; scripts and styles are skipped. Blocks
/// (paragraphs, list items, ...) end a run, so phrases don't span them.
fn weighted_text(html: &str) -> Vec<(String, u32)> {
    let mut out: Vec<(String, u32)> = Vec::new();
    let mut text = String::new();
    let (mut strong, mut skip) = (0usize, 0usize);
    let mut lead = true;
    let mut seen = 0usize;
    let weight = |strong: usize, lead: bool| {
        if strong > 0 || lead {
            STRONG_WEIGHT
        } else {
            BODY_WEIGHT
        }
    };
    let flush = |text: &mut String, w: u32, out: &mut Vec<(String, u32)>| {
        if !text.trim().is_empty() {
            out.push((decode(text), w));
        }
        text.clear();
    };
    let mut rest = html;
    while !rest.is_empty() {
        let Some(open) = rest.find('<') else {
            if skip == 0 {
                text.push_str(rest);
            }
            break;
        };
        if skip == 0 {
            let chunk = &rest[..open];
            text.push_str(chunk);
            seen += chunk.chars().filter(|c| !c.is_whitespace()).count();
        }
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        let tag = &rest[open + 1..open + close];
        rest = &rest[open + close + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        let before = weight(strong, lead);
        match name.as_str() {
            "script" | "style" => {
                skip = if closing {
                    skip.saturating_sub(1)
                } else {
                    skip + 1
                };
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "strong" | "b" | "em" | "i" | "a" => {
                if closing {
                    strong = strong.saturating_sub(1);
                } else if !tag.ends_with('/') {
                    strong += 1;
                }
            }
            _ => {}
        }
        let block = matches!(
            name.as_str(),
            "p" | "div"
                | "br"
                | "li"
                | "ul"
                | "ol"
                | "tr"
                | "td"
                | "th"
                | "table"
                | "blockquote"
                | "pre"
                | "section"
                | "article"
                | "hr"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
        );
        if block && lead && seen > 0 {
            // The first block with text was the lead.
            lead = false;
        }
        if lead && seen >= LEAD_CHARS {
            lead = false;
        }
        if block || weight(strong, lead) != before {
            flush(&mut text, before, &mut out);
        }
    }
    let w = weight(strong, lead);
    flush(&mut text, w, &mut out);
    out
}

/// Decode the common entities (enough for counting words).
fn decode(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&rsquo;", "’")
        .replace("&amp;", "&")
}

/// Rank keyword candidates for an entry with `terms`, given each term's
/// document frequency `df` over `docs` counted entries (including this one),
/// best first. A keyword must count at least `MIN_COUNT` in the entry and
/// occur in at least one other entry; terms in `exclude` (e.g. the feed's
/// title) are skipped. `known` terms (naming a tag in use) score double and
/// may be in up to half of all entries; others in at most a fifth. Phrases
/// score half again (a word is at least as frequent as a phrase it's in,
/// but says less), and `boost` multiplies a term's score (e.g. for names).
pub fn rank(
    terms: &[(String, u32)],
    df: impl Fn(&str) -> u32,
    docs: u32,
    exclude: &[String],
    known: impl Fn(&str) -> bool,
    boost: impl Fn(&str) -> f64,
) -> Vec<String> {
    if docs < MIN_DOCS {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &str)> = terms
        .iter()
        .filter(|(term, tf)| *tf >= MIN_COUNT && !exclude.contains(term))
        .filter_map(|(term, tf)| {
            let known = known(term);
            let max_df = if known { docs / 2 } else { docs / 5 }.max(2);
            let df = df(term);
            (2..=max_df).contains(&df).then(|| {
                let idf = (f64::from(docs) / f64::from(df)).ln();
                let k = if known { 2.0 } else { 1.0 };
                let phrase = if term.contains(' ') {
                    PHRASE_BOOST
                } else {
                    1.0
                };
                (
                    f64::from(*tf) * idf * k * phrase * boost(term),
                    term.as_str(),
                )
            })
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
    scored.into_iter().map(|(_, t)| t.to_string()).collect()
}

/// A sparse TF-IDF vector, normalised to length 1.
pub type Vector = HashMap<String, f64>;

/// TF-IDF vector of an entry's `terms`, given document frequencies over
/// `docs` entries. Words seen in at most one entry (or none) carry no
/// signal for comparing entries and are left out.
pub fn vector(terms: &[(String, u32)], df: impl Fn(&str) -> u32, docs: u32) -> Vector {
    let docs = f64::from(docs.max(1));
    let v: Vector = terms
        .iter()
        .filter_map(|(term, tf)| {
            let df = df(term);
            (df >= 2).then(|| (term.clone(), f64::from(*tf) * (docs / f64::from(df)).ln()))
        })
        .filter(|(_, w)| *w > 0.0)
        .collect();
    normalise(v)
}

fn normalise(mut v: Vector) -> Vector {
    let len = v.values().map(|w| w * w).sum::<f64>().sqrt();
    if len > 0.0 {
        v.values_mut().for_each(|w| *w /= len);
    }
    v
}

/// Average of normalised vectors, keeping the `top` strongest words, and
/// normalised again: a tag's profile.
pub fn centroid<'a>(vectors: impl IntoIterator<Item = &'a Vector>, top: usize) -> Vector {
    let mut sum: Vector = HashMap::new();
    let mut n = 0.0;
    for v in vectors {
        for (term, w) in v {
            *sum.entry(term.clone()).or_default() += w;
        }
        n += 1.0;
    }
    let mut weights: Vec<(String, f64)> = sum.into_iter().map(|(t, w)| (t, w / n)).collect();
    weights.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    weights.truncate(top);
    normalise(weights.into_iter().collect())
}

/// Cosine similarity of two normalised vectors.
pub fn cosine(a: &Vector, b: &Vector) -> f64 {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    small
        .iter()
        .filter_map(|(term, w)| large.get(term).map(|v| w * v))
        .sum()
}

fn is_stop_word(w: &str) -> bool {
    STOP_WORDS.binary_search(&w).is_ok()
}

/// Common English words, plus words that are noise in web articles and
/// their titles ("tips", "weekly", "update"). Sorted (checked by a test) for
/// binary search.
const STOP_WORDS: &[&str] = &[
    "about",
    "above",
    "across",
    "actually",
    "added",
    "after",
    "again",
    "against",
    "ago",
    "ahead",
    "all",
    "almost",
    "along",
    "already",
    "also",
    "although",
    "always",
    "among",
    "and",
    "announcement",
    "announcements",
    "announcing",
    "another",
    "any",
    "anyone",
    "anything",
    "are",
    "aren",
    "around",
    "article",
    "articles",
    "ask",
    "available",
    "away",
    "back",
    "based",
    "because",
    "become",
    "been",
    "before",
    "behind",
    "being",
    "below",
    "best",
    "better",
    "between",
    "big",
    "blog",
    "both",
    "bring",
    "build",
    "but",
    "call",
    "came",
    "can",
    "cannot",
    "case",
    "cases",
    "change",
    "check",
    "click",
    "com",
    "come",
    "comes",
    "coming",
    "comment",
    "comments",
    "could",
    "couldn",
    "daily",
    "day",
    "days",
    "did",
    "didn",
    "different",
    "does",
    "doesn",
    "doing",
    "don",
    "done",
    "down",
    "during",
    "each",
    "early",
    "easy",
    "edition",
    "either",
    "else",
    "end",
    "enough",
    "episode",
    "episodes",
    "even",
    "ever",
    "every",
    "example",
    "far",
    "feel",
    "few",
    "find",
    "first",
    "follow",
    "following",
    "for",
    "found",
    "free",
    "from",
    "full",
    "further",
    "get",
    "gets",
    "getting",
    "give",
    "given",
    "going",
    "good",
    "got",
    "great",
    "guide",
    "guides",
    "had",
    "hadn",
    "has",
    "hasn",
    "have",
    "haven",
    "having",
    "help",
    "her",
    "here",
    "hers",
    "herself",
    "high",
    "him",
    "himself",
    "his",
    "how",
    "however",
    "href",
    "html",
    "http",
    "https",
    "idea",
    "important",
    "including",
    "instead",
    "into",
    "intro",
    "introduction",
    "isn",
    "issue",
    "issues",
    "its",
    "itself",
    "just",
    "keep",
    "kind",
    "know",
    "known",
    "last",
    "late",
    "later",
    "least",
    "less",
    "let",
    "like",
    "likely",
    "line",
    "link",
    "little",
    "long",
    "look",
    "looking",
    "lot",
    "lots",
    "made",
    "main",
    "make",
    "makes",
    "making",
    "many",
    "may",
    "maybe",
    "mean",
    "means",
    "might",
    "mightn",
    "monthly",
    "more",
    "most",
    "much",
    "must",
    "mustn",
    "myself",
    "need",
    "needn",
    "needs",
    "never",
    "new",
    "newer",
    "next",
    "nice",
    "nor",
    "not",
    "notes",
    "nothing",
    "now",
    "number",
    "off",
    "often",
    "old",
    "once",
    "one",
    "ones",
    "only",
    "onto",
    "open",
    "other",
    "others",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "page",
    "part",
    "people",
    "per",
    "place",
    "please",
    "point",
    "possible",
    "post",
    "posted",
    "posts",
    "pretty",
    "probably",
    "put",
    "quite",
    "rather",
    "read",
    "reading",
    "real",
    "really",
    "recap",
    "recent",
    "recently",
    "review",
    "right",
    "roundup",
    "run",
    "running",
    "said",
    "same",
    "say",
    "says",
    "see",
    "seen",
    "set",
    "several",
    "shan",
    "she",
    "should",
    "shouldn",
    "show",
    "shows",
    "side",
    "similar",
    "simple",
    "since",
    "small",
    "some",
    "someone",
    "something",
    "soon",
    "start",
    "still",
    "subscribe",
    "such",
    "sure",
    "take",
    "takes",
    "than",
    "thank",
    "thanks",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "thing",
    "things",
    "think",
    "this",
    "those",
    "though",
    "three",
    "through",
    "time",
    "times",
    "tip",
    "tips",
    "today",
    "together",
    "too",
    "took",
    "top",
    "toward",
    "try",
    "trying",
    "two",
    "under",
    "until",
    "update",
    "updates",
    "upon",
    "use",
    "used",
    "useful",
    "user",
    "users",
    "uses",
    "using",
    "very",
    "via",
    "want",
    "wants",
    "was",
    "wasn",
    "way",
    "ways",
    "week",
    "weekly",
    "weeks",
    "well",
    "went",
    "were",
    "weren",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whole",
    "whom",
    "why",
    "will",
    "with",
    "within",
    "without",
    "won",
    "work",
    "works",
    "would",
    "wouldn",
    "www",
    "year",
    "years",
    "yes",
    "yet",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_words_are_sorted_and_lowercase() {
        assert!(
            STOP_WORDS.windows(2).all(|w| w[0] < w[1]),
            "keep STOP_WORDS sorted"
        );
        assert!(STOP_WORDS.iter().all(|w| *w == w.to_lowercase()));
    }

    fn count(t: &[(String, u32)], w: &str) -> Option<u32> {
        t.iter().find(|(t, _)| t == w).map(|(_, n)| *n)
    }

    #[test]
    fn counting_terms() {
        let t = terms(
            "Async Rust",
            "<div></div><p>The async runtime: tokio.</p><p>Tokio's runtimes and crates; one \
             crate in 2026, and the news on macOS.</p>",
        );
        let get = |w: &str| count(&t, w);
        assert_eq!(get("async"), Some(9), "title 6, first paragraph 3");
        assert_eq!(get("rust"), Some(6));
        assert_eq!(get("tokio"), Some(5), "case and possessive folded");
        assert_eq!(get("runtim"), Some(5), "stemmed: runtime, runtimes");
        assert_eq!(get("crate"), Some(4));
        assert_eq!(get("news"), Some(2));
        assert_eq!(get("maco"), Some(2));
        for gone in ["the", "and", "one", "2026", "on", "p", "s"] {
            assert_eq!(get(gone), None, "{gone}");
        }
        assert_eq!(get("async rust"), Some(6), "a phrase in the title");
        assert_eq!(get("async runtim"), None, "a phrase must occur twice");
        assert_eq!(
            words("C++ and C# devs").collect::<Vec<_>>(),
            vec!["dev"],
            "too short once trimmed"
        );
    }

    #[test]
    fn weights_and_phrases() {
        let html = "<p>intro text here for the lead paragraph</p>\
            <h2>Borrow checker</h2><p>The borrow checker, again: borrow checker.</p>\
            <p><a href=\"x\">Pattern-matching</a> and pattern matching; matching \
            pattern.</p><script>var tracking = 1; tracking()</script>";
        let t = terms("", html);
        let get = |w: &str| count(&t, w);
        assert_eq!(get("lead"), Some(3), "first paragraph");
        assert_eq!(get("borrow checker"), Some(7), "heading 3, body twice");
        assert_eq!(get("pattern match"), Some(5), "link 3, hyphenated or not");
        assert_eq!(get("match pattern"), None, "across a ';' only once");
        assert_eq!(get("track"), None, "scripts are skipped");
        assert_eq!(get("paragraph"), Some(3));
        assert_eq!(get("checker"), Some(7));
    }

    #[test]
    fn spellings_and_names() {
        let s = surfaces(
            "Tokio In Practice",
            "<p>Using Tokio here. Tokio is fast, and the API is nice. \
             Practice makes perfect; practice.</p><p>Runtimes, runtime.</p>",
        );
        let get = |k: &str| s.get(k).map(|s| (s.text.as_str(), s.name));
        assert_eq!(get("tokio"), Some(("Tokio", true)));
        assert_eq!(get("api"), Some(("API", true)));
        assert_eq!(
            get("practic"),
            Some(("practice", false)),
            "only capitalized at sentence starts and in the title"
        );
        assert_eq!(get("runtim"), Some(("runtime", false)), "shortest on a tie");
        assert_eq!(term_key("Machine-Learning"), "machin learn");
        assert_eq!(term_key("C++"), "c++");
    }

    #[test]
    fn vectors_and_similarity() {
        let t = |pairs: &[(&str, u32)]| -> Vec<(String, u32)> {
            pairs.iter().map(|(w, n)| (w.to_string(), *n)).collect()
        };
        let df = |w: &str| match w {
            "tokio" | "async" => 5,
            "garden" => 5,
            "onlyhere" => 1,
            _ => 50,
        };
        let a = vector(&t(&[("tokio", 3), ("async", 2), ("onlyhere", 9)]), df, 100);
        assert!(
            !a.contains_key("onlyhere"),
            "words in one entry carry no signal"
        );
        let len: f64 = a.values().map(|w| w * w).sum();
        assert!((len - 1.0).abs() < 1e-9, "normalised");
        let b = vector(&t(&[("tokio", 1), ("async", 3)]), df, 100);
        let c = vector(&t(&[("garden", 4)]), df, 100);
        assert!(cosine(&a, &b) > 0.7);
        assert_eq!(cosine(&a, &c), 0.0);

        let profile = centroid([&a, &b], 1);
        assert_eq!(profile.len(), 1, "keeps the strongest words");
        assert!(profile.contains_key("tokio") || profile.contains_key("async"));
        assert!(centroid(std::iter::empty(), 5).is_empty());
    }

    #[test]
    fn terms_are_capped() {
        let many: String = (0..1000).map(|i| format!("word{i:04} ")).collect();
        let t = terms(&format!("word0001 word0001 {many}"), "");
        assert_eq!(t.len(), MAX_TERMS, "capped");
        assert!(
            t.iter().any(|(w, n)| w == "word0001" && *n > 3),
            "most frequent kept"
        );
    }

    #[test]
    fn ranking_keywords() {
        let terms: Vec<(String, u32)> = [
            ("tokio", 4),
            ("async", 6),
            ("rust", 5),
            ("unique", 9),
            ("common", 9),
            ("once", 3),
            ("big tent", 4),
        ]
        .iter()
        .map(|(t, n)| (t.to_string(), *n))
        .collect();
        let df = |t: &str| match t {
            "tokio" => 3,
            "async" => 6,
            "rust" => 2,
            "unique" => 1,  // only this entry
            "common" => 40, // more than a fifth of 100
            _ => 2,
        };
        let none = |_: &str| false;
        let one = |_: &str| 1.0;
        let exclude = vec!["rust".to_string()];
        assert_eq!(
            rank(&terms, df, 100, &exclude, none, one),
            vec!["big tent", "async", "tokio"],
            "highest score first; phrases score more"
        );
        assert_eq!(
            rank(&terms, df, 100, &[], none, one),
            vec!["big tent", "rust", "async", "tokio"]
        );
        let common = rank(&terms, df, 100, &[], |t| t == "common", one);
        assert!(
            common.contains(&"common".to_string()),
            "known tags may be common"
        );
        let boosted = rank(&terms, df, 100, &[], none, |t| {
            if t == "async" { 10.0 } else { 1.0 }
        });
        assert_eq!(boosted[0], "async");
        assert!(
            rank(&terms, df, MIN_DOCS - 1, &[], none, one).is_empty(),
            "too few entries yet"
        );
    }
}
