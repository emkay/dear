use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clap::{Parser, Subcommand};

use dear::app::App;
use dear::config::{Config, MAX_DAYS, days_before};
use dear::db::Db;
use dear::feed::clean_line;
use dear::feed::{Fetcher, HttpFetcher};
use dear::model::parse_tags;
use dear::plugin::{self, Registry};
use dear::refresh::{Done, Outcome, Refresher, refresh_feed, store, store_page};
use dear::tagging::Tagger;

#[derive(Parser)]
#[command(version, about = "A terminal RSS reader")]
struct Cli {
    /// Path to config file (default: platform config dir)
    #[arg(long, short)]
    config: Option<PathBuf>,
    /// Override the database path
    #[arg(long)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Subscribe to a feed
    Add {
        url: String,
        #[arg(long, short, default_value = "")]
        title: String,
        /// Tag the feed (repeat for several, or separate with commas)
        #[arg(long = "tag", alias = "folder", value_name = "TAG")]
        tags: Vec<String>,
    },
    /// Subscribe to every feed in an OPML file (does not fetch them)
    Import { file: PathBuf },
    /// Write subscriptions as OPML to a file, or stdout if omitted
    Export { file: Option<PathBuf> },
    /// List feeds with unread/total counts
    List,
    /// Unsubscribe from a feed by id
    Remove { id: i64 },
    /// Fetch all feeds without starting the UI
    Refresh,
    /// Delete old archived entries (see `general.delete_read_after_days`)
    Cleanup {
        /// Delete archived entries older than this many days, overriding the config
        #[arg(long)]
        days: Option<u64>,
    },
    /// Recompute automatic tags for all stored entries (after changing [tags])
    Retag,
    /// Propose [tags.implies] and [tags.aliases] from how your tags occur together
    Implications,
    /// Show read / unread counts
    Stats,
    /// List available plugins
    Plugins,
    /// List actions and their keys, including overrides from the config
    Keys,
    /// Print config and database paths
    Paths,
}

/// Proposals as config to paste, with a comment on each.
fn format_proposals(proposals: &[dear::tagging::Proposal]) -> String {
    use dear::tagging::Proposal;
    let quote = |s: &str| toml_string(s);
    let mut implies: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    let mut aliases = String::new();
    for p in proposals {
        match p {
            Proposal::Implies {
                tag,
                implies: b,
                both,
                entries,
            } => {
                let note = format!("{b} on {both} of {entries}");
                match implies.iter_mut().find(|(t, _, _)| t == tag) {
                    Some((_, list, notes)) => {
                        list.push(quote(b));
                        notes.push(note);
                    }
                    None => implies.push((tag.clone(), vec![quote(b)], vec![note])),
                }
            }
            Proposal::Alias { a, b, entries } => aliases.push_str(&format!(
                "# {a} and {b} are on the same {entries} entries\n# {} = [{}]\n",
                quote(a),
                quote(b)
            )),
        }
    }
    let mut out = String::new();
    if !implies.is_empty() {
        out.push_str("[tags.implies]\n");
        for (tag, list, notes) in implies {
            out.push_str(&format!(
                "{} = [{}]  # {}\n",
                quote(&tag),
                list.join(", "),
                notes.join(", ")
            ));
        }
    }
    if !aliases.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("# Maybe the same tag ([tags.aliases]):\n");
        out.push_str(&aliases);
    }
    out
}

/// `s` as a TOML basic string (tag names come from feeds: escape them).
fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Store results as `outstanding` jobs finish on `refresher`, printing a
/// line per feed. Pages of new entries (for plugins that want them) are
/// queued and waited for too. Returns how many tags pages suggested.
fn run(
    db: &mut Db,
    plugins: &Registry,
    tagger: &Tagger,
    refresher: &Refresher,
    mut outstanding: usize,
) -> Result<usize> {
    let mut page_tags = 0;
    while outstanding > 0 {
        let Some(done) = refresher.recv() else { break };
        outstanding -= 1;
        match done {
            Done::Feed { feed, result } => {
                let Some(report) = store(db, plugins, tagger, &feed, result, Utc::now())? else {
                    continue;
                };
                for page in &report.pages {
                    refresher.spawn_page(page.clone());
                    outstanding += 1;
                }
                let line = format!(
                    "{}: {}",
                    clean_line(&feed.title),
                    clean_line(&report.describe())
                );
                match report.outcome {
                    Outcome::Failed { .. } => eprintln!("{line}"),
                    _ => println!("{line}"),
                }
            }
            // Pages are best effort: a failure to store one (e.g. the TUI
            // holding the write lock) shouldn't stop the feeds still coming.
            Done::Page { job, result } => match store_page(db, tagger, &job, result) {
                Ok(n) => page_tags += n,
                Err(e) => eprintln!(
                    "page {}: {}",
                    clean_line(&job.url),
                    clean_line(&format!("{e:#}"))
                ),
            },
        }
    }
    Ok(page_tags)
}

fn main() -> std::process::ExitCode {
    match real_main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // Errors can carry text from feeds or OPML files: print them
            // through clean_line so they can't send escape sequences.
            eprintln!("Error: {}", clean_line(&format!("{e:#}")));
            std::process::ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let mut config = Config::load(cli.config.as_deref())?;
    config
        .ui
        .resolve_colors(std::env::var_os("NO_COLOR").as_deref());
    if let Some(db) = cli.db {
        config.database = Some(db);
    }

    if let Some(Command::Plugins) = cli.command {
        for p in plugin::builtin() {
            let on = config.plugins.enabled.iter().any(|n| n == p.name());
            println!(
                "{} {:<16} {}",
                if on { "*" } else { " " },
                p.name(),
                p.description()
            );
        }
        return Ok(());
    }

    if let Some(Command::Keys) = cli.command {
        let keymap = dear::keys::Keymap::new(&config.keys).context("invalid [keys] in config")?;
        for action in dear::keys::Action::ALL {
            let keys: Vec<_> = keymap.keys(action).iter().map(|k| k.to_string()).collect();
            println!("{:<16} {}", action.name(), keys.join(", "));
        }
        return Ok(());
    }

    let plugins = Arc::new(
        Registry::from_names(&config.plugins.enabled)
            .map_err(|unknown| anyhow!("unknown plugin(s) in config: {}", unknown.join(", ")))?,
    );
    let db_path = config.database_path()?;
    let mut db = Db::open(&db_path)?;
    let tagger = Tagger::new(&config.tags)?;
    let fetcher: Arc<dyn Fetcher> = Arc::new(HttpFetcher::new(
        Duration::from_secs(config.general.timeout_secs),
        &config.general.private_hosts,
    ));

    match cli.command {
        None => {
            let app = App::new(db, plugins, config)?;
            dear::tui::run(app, fetcher)?;
        }
        Some(Command::Add { url, title, tags }) => {
            let feed = db.add_feed(&url, &title)?;
            db.set_feed_tags(feed.id, &parse_tags(&tags.join(",")))?;
            println!("added feed {}", feed.id);
            let report = refresh_feed(&mut db, &*fetcher, &plugins, &tagger, &feed)?;
            match report.outcome {
                Outcome::Failed { error, .. } => {
                    bail!("fetching feed: {}", clean_line(&error))
                }
                Outcome::Gone => bail!("fetching feed: gone (HTTP 410)"),
                _ => println!("fetched: {}", clean_line(&report.describe())),
            }
            if !report.pages.is_empty() {
                let g = &config.general;
                let refresher = Refresher::new(
                    fetcher,
                    Arc::clone(&plugins),
                    g.max_concurrent_fetches,
                    g.max_fetches_per_host,
                );
                for page in &report.pages {
                    refresher.spawn_page(page.clone());
                }
                let n = run(&mut db, &plugins, &tagger, &refresher, report.pages.len())?;
                println!("suggested {n} new tags from article pages");
            }
        }
        Some(Command::Import { file }) => {
            let xml = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let summary = dear::opml::import(&db, &xml)?;
            println!(
                "imported {} feeds ({} already subscribed); run `dear refresh` to fetch them",
                summary.added.len(),
                summary.skipped
            );
        }
        Some(Command::Export { file }) => {
            let xml = dear::opml::write(&db.feeds()?);
            match file {
                Some(path) => std::fs::write(&path, xml)
                    .with_context(|| format!("writing {}", path.display()))?,
                None => print!("{xml}"),
            }
        }
        Some(Command::List) => {
            for s in db.feed_summaries()? {
                // Titles, URLs and tags can come from feeds or OPML files:
                // strip control characters before printing them.
                let gone = if s.feed.gone { " (gone)" } else { "" };
                let tags = if s.feed.tags.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", clean_line(&s.feed.tags.join(", ")))
                };
                println!(
                    "{:>4}  {:>4}/{:<4}  {tags}{}{gone}  <{}>",
                    s.feed.id,
                    s.unread,
                    s.total,
                    clean_line(&s.feed.title),
                    clean_line(&s.feed.url)
                );
            }
        }
        Some(Command::Remove { id }) => {
            db.delete_feed(id)?;
            println!("removed feed {id}");
        }
        Some(Command::Refresh) => {
            // Fetch in parallel (bounded, one request per host); store and
            // report each feed as it finishes.
            let (live, gone): (Vec<_>, Vec<_>) = db.feeds()?.into_iter().partition(|f| !f.gone);
            let g = &config.general;
            let refresher = Refresher::new(
                fetcher,
                Arc::clone(&plugins),
                g.max_concurrent_fetches,
                g.max_fetches_per_host,
            );
            for feed in &live {
                refresher.spawn(feed.clone());
            }
            let page_tags = run(&mut db, &plugins, &tagger, &refresher, live.len())?;
            if plugins.wants_pages() {
                println!("suggested {page_tags} new tags from article pages");
            }
            if !gone.is_empty() {
                println!(
                    "skipped {} feeds that are gone (HTTP 410); `dear list` shows them",
                    gone.len()
                );
            }
            if let Some(cutoff) = config.general.delete_read_before(Utc::now()) {
                println!(
                    "cleaned up {} old archived entries",
                    db.delete_old_read(cutoff)?
                );
            }
        }
        Some(Command::Retag) => {
            let merged = db.merge_tags(tagger.alias_pairs())?;
            if merged > 0 {
                println!("merged {merged} tags into the tags they are the same as");
            }
            let (df, docs) = if tagger.uses_terms() {
                db.rebuild_term_index(dear::keywords::terms)?
            } else {
                Default::default()
            };
            let lookup = |w: &str| df.get(w).copied().unwrap_or(0);
            let model = if tagger.max_learned() > 0 {
                dear::learn::Model::from_db(&db, lookup, docs)?
            } else {
                dear::learn::Model::default()
            };
            let known = tagger.known(&db.tags_in_use()?);
            let n = db.retag(|s, boilerplate| {
                tagger.retag_suggestions(s, &df, docs, &model, &known, boilerplate)
            })?;
            println!(
                "suggested or applied {n} tags ({docs} entries, {} terms)",
                df.len()
            );
        }
        Some(Command::Implications) => {
            let proposals = tagger.propose(&db.tag_pairs(dear::tagging::PROPOSE_MIN_ENTRIES)?);
            if proposals.is_empty() {
                println!(
                    "no proposals: no tag on {} or more entries is almost always with another",
                    dear::tagging::PROPOSE_MIN_ENTRIES
                );
            }
            print!("{}", format_proposals(&proposals));
        }
        Some(Command::Cleanup { days }) => {
            let days = match days {
                Some(0) => bail!("--days must be at least 1"),
                Some(d) if d > MAX_DAYS => bail!("--days must be at most {MAX_DAYS}"),
                Some(d) => d,
                None if config.general.delete_read_after_days == 0 => {
                    bail!("cleanup is off: pass --days N or set general.delete_read_after_days")
                }
                None => config.general.delete_read_after_days,
            };
            let cutoff = days_before(Utc::now(), days).context("--days is out of range")?;
            println!(
                "cleaned up {} old archived entries",
                db.delete_old_read(cutoff)?
            );
        }
        Some(Command::Stats) => {
            let s = db.stats()?;
            println!("feeds:         {}", s.feeds);
            println!("entries:       {}", s.entries);
            println!("unread:        {}", s.unread);
            println!("read:          {}", s.read);
            println!("starred:       {}", s.starred);
            println!("lifetime read: {}", s.lifetime_read);
        }
        Some(Command::Paths) => {
            if let Some(p) = cli.config.or_else(Config::default_path) {
                println!("config:   {}", p.display());
            }
            println!("database: {}", db_path.display());
        }
        Some(Command::Plugins | Command::Keys) => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dear::tagging::Proposal;

    #[test]
    fn proposals_as_config() {
        let out = format_proposals(&[
            Proposal::Implies {
                tag: "tokio".into(),
                implies: "rust".into(),
                both: 9,
                entries: 10,
            },
            Proposal::Implies {
                tag: "tokio".into(),
                implies: "async".into(),
                both: 10,
                entries: 10,
            },
            Proposal::Alias {
                a: "ml".into(),
                b: "say \"hi\"".into(),
                entries: 6,
            },
        ]);
        assert_eq!(
            out,
            "[tags.implies]\n\
             \"tokio\" = [\"rust\", \"async\"]  # rust on 9 of 10, async on 10 of 10\n\
             \n\
             # Maybe the same tag ([tags.aliases]):\n\
             # ml and say \"hi\" are on the same 6 entries\n\
             # \"ml\" = [\"say \\\"hi\\\"\"]\n"
        );
        let parsed: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(
            parsed["tags"]["implies"]["tokio"].as_array().unwrap().len(),
            2
        );
    }
}
