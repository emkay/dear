//! TOML configuration.
//!
//! Default location is `$XDG_CONFIG_HOME/dear/config.toml` (or the platform
//! equivalent). Every field is optional so an empty or missing file is valid.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::format::StrftimeItems;
use chrono::{DateTime, TimeDelta, Utc};
use directories::ProjectDirs;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Path to the SQLite database. Defaults to the platform data dir.
    pub database: Option<PathBuf>,
    pub general: General,
    pub ui: Ui,
    pub plugins: Plugins,
    pub tags: Tags,
    /// Key bindings per action, replacing that action's defaults. See
    /// `crate::keys` for names and syntax.
    pub keys: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct General {
    /// Refresh every feed when the TUI starts.
    pub refresh_on_start: bool,
    /// While the TUI is open, refresh feeds not fetched for this many
    /// minutes. `0` disables auto-refresh.
    pub refresh_interval_mins: u64,
    /// HTTP timeout in seconds when fetching feeds.
    pub timeout_secs: u64,
    /// How many feeds to fetch at once.
    pub max_concurrent_fetches: usize,
    /// How many requests to send to one host at once.
    pub max_fetches_per_host: usize,
    /// Delete archived entries older than this many days. Starred entries
    /// and anything still on the dashboard are never deleted, and deleted
    /// ones are not re-added by later refreshes. `0` keeps everything.
    pub delete_read_after_days: u64,
}

impl General {
    /// Cutoff for deleting old read entries, or `None` if cleanup is off.
    pub fn delete_read_before(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        days_before(now, self.delete_read_after_days)
    }
}

/// Upper bound for day counts in the config (100 years).
pub const MAX_DAYS: u64 = 36_500;

/// `now` minus `days`, or `None` when `days` is 0 or out of range.
pub fn days_before(now: DateTime<Utc>, days: u64) -> Option<DateTime<Utc>> {
    i64::try_from(days)
        .ok()
        .filter(|&d| d > 0)
        .and_then(TimeDelta::try_days)
        .and_then(|d| now.checked_sub_signed(d))
}

impl Default for General {
    fn default() -> Self {
        Self {
            refresh_on_start: false,
            refresh_interval_mins: 30,
            timeout_secs: 20,
            max_concurrent_fetches: 4,
            max_fetches_per_host: 1,
            delete_read_after_days: 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    /// `strftime` format used for entry dates.
    pub date_format: String,
    /// Maximum width of rendered entry text.
    pub reader_width: u16,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            date_format: "%Y-%m-%d %H:%M".into(),
            reader_width: 100,
        }
    }
}

/// Automatic tag suggestions.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Tags {
    /// Suggest the feed's own `<category>` values as tags.
    pub categories: bool,
    /// Suggest distinctive words from entries as tags.
    pub keywords: bool,
    /// At most this many keyword suggestions per entry (0 turns them off).
    pub max_keywords: usize,
    /// Suggest tags you've used on similar entries.
    pub learned: bool,
    /// At most this many learned suggestions per entry (0 turns them off).
    pub max_learned: usize,
    pub rules: Vec<TagRule>,
}

impl Default for Tags {
    fn default() -> Self {
        Self {
            categories: true,
            keywords: true,
            max_keywords: 3,
            learned: true,
            max_learned: 2,
            rules: Vec::new(),
        }
    }
}

/// `[[tags.rules]]`: suggest `tag` for entries where `pattern` (a regex)
/// matches any of the `match` fields.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TagRule {
    pub tag: String,
    pub pattern: String,
    /// Fields to search: "title", "content", "link", "author", "feed"
    /// (the feed's URL), "category". Defaults to title and content.
    #[serde(default = "TagRule::default_fields", rename = "match")]
    pub fields: Vec<String>,
    /// Apply the tag directly instead of suggesting it.
    #[serde(default)]
    pub accept: bool,
}

impl TagRule {
    pub const FIELDS: &[&str] = &["title", "content", "link", "author", "feed", "category"];

    fn default_fields() -> Vec<String> {
        vec!["title".into(), "content".into()]
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Plugins {
    /// Names of plugins to enable, in the order they run.
    pub enabled: Vec<String>,
}

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("", "", "dear")
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        project_dirs().map(|d| d.config_dir().join("config.toml"))
    }

    /// Load from `path`, or the default path. A missing file yields defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = match path {
            Some(p) => p.to_path_buf(),
            None => match Self::default_path() {
                Some(p) => p,
                None => return Ok(Self::default()),
            },
        };
        match std::fs::read_to_string(&path) {
            Ok(s) => Self::parse(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        let config: Self = toml::from_str(s)?;
        let g = &config.general;
        if g.delete_read_after_days > MAX_DAYS {
            bail!("general.delete_read_after_days must be at most {MAX_DAYS}");
        }
        if g.refresh_interval_mins > MAX_DAYS * 24 * 60 {
            bail!("general.refresh_interval_mins is too large");
        }
        if !(1..=32).contains(&g.max_concurrent_fetches) {
            bail!("general.max_concurrent_fetches must be between 1 and 32");
        }
        if !(1..=32).contains(&g.max_fetches_per_host) {
            bail!("general.max_fetches_per_host must be between 1 and 32");
        }
        if g.timeout_secs == 0 {
            bail!("general.timeout_secs must be at least 1");
        }
        if config.tags.max_keywords > 10 {
            bail!("tags.max_keywords must be at most 10");
        }
        if config.tags.max_learned > 5 {
            bail!("tags.max_learned must be at most 5");
        }
        crate::tagging::Tagger::new(&config.tags)?;
        // An invalid strftime specifier would make every date render panic.
        StrftimeItems::new(&config.ui.date_format)
            .parse()
            .map_err(|e| anyhow!("ui.date_format {:?}: {e}", config.ui.date_format))?;
        Ok(config)
    }

    pub fn database_path(&self) -> Result<PathBuf> {
        if let Some(p) = &self.database {
            return Ok(p.clone());
        }
        let dirs = project_dirs().context("could not determine data directory")?;
        Ok(dirs.data_dir().join("dear.db"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_default() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn parses_full() {
        let c = Config::parse(
            r#"
            database = "/tmp/x.db"
            [general]
            refresh_on_start = true
            [ui]
            reader_width = 80
            [plugins]
            enabled = ["reading-time"]
            [keys]
            down = ["j", "Ctrl-n"]
            "#,
        )
        .unwrap();
        assert_eq!(c.database, Some(PathBuf::from("/tmp/x.db")));
        assert!(c.general.refresh_on_start);
        assert_eq!(c.general.timeout_secs, 20);
        assert_eq!(c.general.refresh_interval_mins, 30);
        assert_eq!(c.ui.reader_width, 80);
        assert_eq!(c.plugins.enabled, vec!["reading-time"]);
        assert_eq!(c.keys["down"], vec!["j", "Ctrl-n"]);
    }

    #[test]
    fn cleanup_cutoff() {
        let now = Utc::now();
        let mut g = General::default();
        assert_eq!(g.delete_read_before(now), None, "off by default");
        g.delete_read_after_days = 30;
        assert_eq!(g.delete_read_before(now), Some(now - TimeDelta::days(30)));
        assert_eq!(days_before(now, u64::MAX), None);
    }

    #[test]
    fn rejects_out_of_range_durations() {
        assert!(Config::parse("[general]\ndelete_read_after_days = 36500").is_ok());
        assert!(Config::parse("[general]\ndelete_read_after_days = 36501").is_err());
        assert!(Config::parse("[general]\nrefresh_interval_mins = 99999999999").is_err());
    }

    #[test]
    fn rejects_bad_date_format_and_timeout() {
        assert!(Config::parse("[ui]\ndate_format = \"%d %b %Y\"").is_ok());
        let err = Config::parse("[ui]\ndate_format = \"%Q\"").unwrap_err();
        assert!(err.to_string().contains("ui.date_format"), "{err}");
        assert!(Config::parse("[general]\ntimeout_secs = 0").is_err());
        assert!(Config::parse("[general]\nmax_concurrent_fetches = 0").is_err());
        assert!(Config::parse("[general]\nmax_fetches_per_host = 0").is_err());
        assert_eq!(Config::default().general.max_fetches_per_host, 1);
    }

    #[test]
    fn tag_rules() {
        let c = Config::parse(
            r#"
            [tags]
            categories = false
            [[tags.rules]]
            tag = "rust"
            pattern = '(?i)\brust\b'
            [[tags.rules]]
            tag = "releases"
            pattern = "github.com/.*/releases"
            match = ["feed"]
            accept = true
            "#,
        )
        .unwrap();
        assert!(!c.tags.categories);
        assert_eq!(c.tags.rules[0].fields, vec!["title", "content"]);
        assert!(c.tags.rules[1].accept);
        assert!(
            Config::default().tags.categories,
            "categories on by default"
        );
        assert!(Config::default().tags.keywords && Config::default().tags.max_keywords == 3);
        assert!(Config::parse("[tags]\nmax_keywords = 11").is_err());

        let err = |toml: &str| Config::parse(toml).unwrap_err().to_string();
        assert!(err("[[tags.rules]]\ntag = \"x\"\npattern = \"(\"").contains("tags.rules[0]"));
        assert!(err("[[tags.rules]]\ntag = \" \"\npattern = \"x\"").contains("tag"));
        assert!(
            err("[[tags.rules]]\ntag = \"x\"\npattern = \"x\"\nmatch = [\"body\"]")
                .contains("body")
        );
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("bogus = 1").is_err());
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(Some(&dir.path().join("nope.toml"))).unwrap();
        assert_eq!(c, Config::default());
    }
}
