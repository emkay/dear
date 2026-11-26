//! Keyword tag suggestions: words that are frequent in an entry but rare
//! across the user's own stored entries (TF-IDF), after dropping common
//! English words. Offline, English only.

use std::collections::HashMap;

use crate::tagging::plain_text;

/// No keyword suggestions until this many entries have been counted:
/// "rare across your entries" means nothing with only a handful.
pub const MIN_DOCS: u32 = 20;
/// Weight of a word in the title compared to one in the body.
const TITLE_WEIGHT: u32 = 3;

/// Word counts for an entry: lowercased words of the title (weighted) and
/// the body's text, without stop words, numbers or very short words. A
/// plural is counted as its singular when the singular also occurs.
pub fn terms(title: &str, html: &str) -> Vec<(String, u32)> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for (text, weight) in [(title.to_string(), TITLE_WEIGHT), (plain_text(html), 1)] {
        for word in words(&text) {
            *counts.entry(word).or_default() += weight;
        }
    }
    // Merge "crates" into "crate" only if "crate" is there too, so words
    // that merely end in s ("news", "macos") are left alone.
    let plurals: Vec<String> = counts
        .keys()
        .filter(|w| w.len() > 3 && w.ends_with('s'))
        .filter(|w| counts.contains_key(&w[..w.len() - 1]))
        .cloned()
        .collect();
    for plural in plurals {
        if let Some(n) = counts.remove(&plural) {
            *counts
                .entry(plural[..plural.len() - 1].to_string())
                .or_default() += n;
        }
    }
    let mut terms: Vec<(String, u32)> = counts.into_iter().collect();
    // Keep the most frequent words: plenty for keywords and similarity,
    // and an adversarial entry can't produce millions of terms.
    if terms.len() > MAX_TERMS {
        terms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        terms.truncate(MAX_TERMS);
    }
    terms.sort();
    terms
}

/// Words counted per entry.
pub const MAX_TERMS: usize = 300;

/// Candidate words in `text`, lowercased.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_alphanumeric() || c == '+' || c == '#'))
        .map(|w| w.trim_matches(|c| c == '+' || c == '#'))
        .filter(|w| (3..=30).contains(&w.chars().count()))
        .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_lowercase)
        .filter(|w| !is_stop_word(w))
}

/// Pick up to `max` keywords for an entry with `terms`, given each word's
/// document frequency `df` over `docs` counted entries (including this one).
/// A keyword must occur at least twice in the entry, in at least one other
/// entry, and in at most a fifth of all entries; words in `exclude` (e.g.
/// the feed's title) are skipped.
pub fn pick(
    terms: &[(String, u32)],
    df: impl Fn(&str) -> u32,
    docs: u32,
    exclude: &[String],
    max: usize,
) -> Vec<String> {
    if docs < MIN_DOCS || max == 0 {
        return Vec::new();
    }
    let max_df = (docs / 5).max(2);
    let mut scored: Vec<(f64, &str)> = terms
        .iter()
        .filter(|(term, tf)| *tf >= 2 && !exclude.contains(term))
        .filter_map(|(term, tf)| {
            let df = df(term);
            (2..=max_df).contains(&df).then(|| {
                let idf = (f64::from(docs) / f64::from(df)).ln();
                (f64::from(*tf) * idf, term.as_str())
            })
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(max)
        .map(|(_, t)| t.to_string())
        .collect()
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

    #[test]
    fn counting_terms() {
        let t = terms(
            "Async Rust",
            "<p>The async runtime: tokio. Tokio's <b>runtimes</b> and crates; one crate \
             in 2026, and the news on macOS.</p>",
        );
        let get = |w: &str| t.iter().find(|(t, _)| t == w).map(|(_, n)| *n);
        assert_eq!(get("async"), Some(4), "title counts three times");
        assert_eq!(get("rust"), Some(3));
        assert_eq!(get("tokio"), Some(2), "case and possessive folded");
        assert_eq!(
            get("runtime"),
            Some(2),
            "plural merged into a present singular"
        );
        assert_eq!(get("crate"), Some(2));
        assert_eq!(get("news"), Some(1), "no singular present: left alone");
        assert_eq!(get("macos"), Some(1));
        for gone in ["the", "and", "one", "2026", "on", "p", "b"] {
            assert_eq!(get(gone), None, "{gone}");
        }
        assert_eq!(
            words("C++ and C# devs").collect::<Vec<_>>(),
            vec!["devs"],
            "too short once trimmed"
        );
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
    fn picking_keywords() {
        let terms: Vec<(String, u32)> = [
            ("tokio", 4),
            ("async", 3),
            ("rust", 5),
            ("unique", 9),
            ("common", 9),
            ("once", 1),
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
        let exclude = vec!["rust".to_string()];
        assert_eq!(pick(&terms, df, 100, &exclude, 3), vec!["tokio", "async"]);
        assert_eq!(
            pick(&terms, df, 100, &[], 1),
            vec!["rust"],
            "highest score first"
        );
        assert!(
            pick(&terms, df, MIN_DOCS - 1, &[], 3).is_empty(),
            "too few entries yet"
        );
        assert!(pick(&terms, df, 100, &[], 0).is_empty());
    }
}
