use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};

use dear::app::App;
use dear::config::Config;
use dear::db::Db;
use dear::feed::HttpFetcher;
use dear::plugin::{self, Registry};
use dear::refresh::refresh_feed;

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
    },
    /// List feeds with unread/total counts
    List,
    /// Unsubscribe from a feed by id
    Remove { id: i64 },
    /// Fetch all feeds without starting the UI
    Refresh,
    /// Show read / unread counts
    Stats,
    /// List available plugins
    Plugins,
    /// Print config and database paths
    Paths,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut config = Config::load(cli.config.as_deref())?;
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

    let plugins = Registry::from_names(&config.plugins.enabled)
        .map_err(|unknown| anyhow!("unknown plugin(s) in config: {}", unknown.join(", ")))?;
    let db_path = config.database_path()?;
    let mut db = Db::open(&db_path)?;
    let fetcher = HttpFetcher::new(Duration::from_secs(config.general.timeout_secs));

    match cli.command {
        None => {
            let app = App::new(db, plugins, config)?;
            dear::tui::run(app, Arc::new(fetcher))?;
        }
        Some(Command::Add { url, title }) => {
            let feed = db.add_feed(&url, &title)?;
            println!("added feed {}", feed.id);
            let n = refresh_feed(&mut db, &fetcher, &plugins, &feed).context("fetching feed")?;
            println!("fetched {n} entries");
        }
        Some(Command::List) => {
            for s in db.feed_summaries()? {
                println!(
                    "{:>4}  {:>4}/{:<4}  {}  <{}>",
                    s.feed.id, s.unread, s.total, s.feed.title, s.feed.url
                );
            }
        }
        Some(Command::Remove { id }) => {
            db.delete_feed(id)?;
            println!("removed feed {id}");
        }
        Some(Command::Refresh) => {
            for feed in db.feeds()? {
                match refresh_feed(&mut db, &fetcher, &plugins, &feed) {
                    Ok(n) => println!("{}: {n} new", feed.title),
                    Err(e) => eprintln!("{}: {e:#}", feed.title),
                }
            }
        }
        Some(Command::Stats) => {
            let s = db.stats()?;
            println!("feeds:         {}", s.feeds);
            println!("entries:       {}", s.entries);
            println!("unread:        {}", s.unread);
            println!("read:          {}", s.read);
            println!("lifetime read: {}", s.lifetime_read);
        }
        Some(Command::Paths) => {
            if let Some(p) = cli.config.or_else(Config::default_path) {
                println!("config:   {}", p.display());
            }
            println!("database: {}", db_path.display());
        }
        Some(Command::Plugins) => unreachable!(),
    }
    Ok(())
}
