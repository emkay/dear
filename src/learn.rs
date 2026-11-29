//! Learned tag suggestions: each tag gets a profile, the average TF-IDF
//! vector of entries carrying it (tagged directly or through their feed),
//! and new entries close to a profile get that tag suggested. Offline, no
//! machine-learning dependencies; it gets better the more you tag.

use std::collections::HashMap;

use anyhow::Result;

use crate::db::Db;
use crate::keywords::{self, Vector};

/// A tag needs this many example entries before it is learned.
pub const MIN_EXAMPLES: usize = 3;
/// Most recent examples used per tag, to keep building cheap.
pub const EXAMPLES_PER_TAG: usize = 100;
/// Words kept in a tag's profile.
const PROFILE_TERMS: usize = 50;
/// Cosine similarity an entry needs to a profile to get that tag suggested.
pub const THRESHOLD: f64 = 0.25;

#[derive(Debug, Default)]
pub struct Model {
    profiles: Vec<(String, Vector)>,
}

impl Model {
    /// Build profiles from `(tag, terms)` examples; tags with fewer than
    /// [`MIN_EXAMPLES`] are skipped.
    pub fn build(
        examples: &[(String, Vec<(String, u32)>)],
        df: impl Fn(&str) -> u32,
        docs: u32,
    ) -> Self {
        let mut by_tag: HashMap<String, (String, Vec<Vector>)> = HashMap::new();
        for (tag, terms) in examples {
            let v = keywords::vector(terms, &df, docs);
            if !v.is_empty() {
                by_tag
                    .entry(tag.to_lowercase())
                    .or_insert_with(|| (tag.clone(), Vec::new()))
                    .1
                    .push(v);
            }
        }
        let mut profiles: Vec<(String, Vector)> = by_tag
            .into_values()
            .filter(|(_, vs)| vs.len() >= MIN_EXAMPLES)
            .map(|(tag, vs)| (tag, keywords::centroid(&vs, PROFILE_TERMS)))
            .collect();
        profiles.sort_by(|a, b| a.0.cmp(&b.0));
        Self { profiles }
    }

    /// Build from the examples stored in `db`.
    pub fn from_db(db: &Db) -> Result<Self> {
        let examples = db.training_examples(EXAMPLES_PER_TAG)?;
        let df = db.term_dfs(
            examples
                .iter()
                .flat_map(|(_, t)| t.iter().map(|(w, _)| w.as_str())),
        )?;
        Ok(Self::build(
            &examples,
            |w| df.get(w).copied().unwrap_or(0),
            db.keyword_docs()?,
        ))
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// Similarity of `entry` to every profile, most similar first.
    pub fn scores(&self, entry: &Vector) -> Vec<(String, f64)> {
        let mut scored: Vec<(String, f64)> = self
            .profiles
            .iter()
            .map(|(tag, profile)| (tag.clone(), keywords::cosine(entry, profile)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored
    }

    /// Up to `max` tags whose profile is at least [`THRESHOLD`] similar to
    /// `entry`, most similar first.
    pub fn suggest(&self, entry: &Vector, max: usize) -> Vec<(String, f64)> {
        let mut scored = self.scores(entry);
        scored.retain(|(_, score)| *score >= THRESHOLD);
        scored.truncate(max);
        scored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(words: &str) -> Vec<(String, u32)> {
        let mut counts: HashMap<String, u32> = HashMap::new();
        for w in words.split_whitespace() {
            *counts.entry(w.to_string()).or_default() += 1;
        }
        counts.into_iter().collect()
    }

    #[test]
    fn learns_profiles_and_suggests() {
        // Every word is in a few entries, so it carries signal.
        let df = |_: &str| 5;
        let examples: Vec<(String, Vec<(String, u32)>)> = vec![
            ("Rust".into(), terms("borrow checker lifetime borrow")),
            ("rust".into(), terms("lifetime trait borrow")),
            ("Rust".into(), terms("trait checker cargo")),
            ("garden".into(), terms("soil water seeds soil")),
            ("garden".into(), terms("water compost")),
        ];
        let model = Model::build(&examples, df, 100);
        assert!(!model.is_empty());
        let rusty = keywords::vector(&terms("borrow lifetime trait trait"), df, 100);
        let suggested = model.suggest(&rusty, 2);
        assert_eq!(
            suggested.len(),
            1,
            "garden has too few examples: {suggested:?}"
        );
        assert_eq!(suggested[0].0, "Rust", "first spelling of the tag");

        let unrelated = keywords::vector(&terms("weather forecast rain"), df, 100);
        assert!(model.suggest(&unrelated, 2).is_empty());
        assert!(Model::default().suggest(&rusty, 2).is_empty());
    }
}
