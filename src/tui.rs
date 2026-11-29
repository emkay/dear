//! Terminal event loop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};

use crate::app::App;
use crate::feed::Fetcher;
use crate::refresh::{Done, Refresher};
use crate::ui;

/// How often to look for feeds due for auto-refresh.
const DUE_CHECK_EVERY: Duration = Duration::from_secs(60);
/// How often to delete old read entries (if enabled).
const CLEANUP_EVERY: Duration = Duration::from_secs(60 * 60);

pub fn run(mut app: App, fetcher: Arc<dyn Fetcher>) -> Result<()> {
    let g = &app.config.general;
    let refresher = Refresher::new(
        fetcher,
        Arc::clone(&app.plugins),
        g.max_concurrent_fetches,
        g.max_fetches_per_host,
    );
    app.queue_startup(Utc::now())?;
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, &refresher);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, refresher: &Refresher) -> Result<()> {
    // `None` runs immediately on start.
    let mut last_due_check: Option<Instant> = None;
    let mut last_cleanup: Option<Instant> = None;
    while !app.should_quit {
        if last_cleanup.is_none_or(|t| t.elapsed() >= CLEANUP_EVERY) {
            match app.cleanup(Utc::now()) {
                // Skipped while reading: try again on the next tick.
                Ok(None) => {}
                Ok(Some(_)) => last_cleanup = Some(Instant::now()),
                Err(e) => {
                    last_cleanup = Some(Instant::now());
                    app.status = Some(format!("cleanup failed: {e:#}"));
                }
            }
        }
        if last_due_check.is_none_or(|t| t.elapsed() >= DUE_CHECK_EVERY) {
            last_due_check = Some(Instant::now());
            if let Err(e) = app.queue_due(Utc::now()) {
                app.status = Some(format!("error: {e:#}"));
            }
        }
        for feed in app.start_refreshes() {
            refresher.spawn(feed);
        }
        for page in app.page_queue.drain(..) {
            refresher.spawn_page(page);
        }
        // Store whatever finished, then update the view once.
        while let Some(done) = refresher.try_recv() {
            let stored = match done {
                Done::Feed { feed, result } => app.store_fetch(&feed, result),
                Done::Page { job, result } => app.store_page(&job, result),
            };
            if let Err(e) = stored {
                app.status = Some(format!("error: {e:#}"));
            }
        }
        if let Err(e) = app.refresh_view() {
            app.status = Some(format!("error: {e:#}"));
        }
        if let Some(link) = app.open_request.take() {
            open_in_browser(app, &link);
        }

        terminal.draw(|f| ui::draw(f, app))?;

        if event::poll(Duration::from_millis(200))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key);
        }
    }
    Ok(())
}

fn open_in_browser(app: &mut App, link: &str) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let res = std::process::Command::new(cmd)
        .arg(link)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    app.status = Some(match res {
        Ok(_) => format!("opened {link}"),
        Err(e) => format!("could not open link: {e}"),
    });
}
