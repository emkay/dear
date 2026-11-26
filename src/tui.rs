//! Terminal event loop.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};

use crate::app::App;
use crate::feed::Fetcher;
use crate::refresh::Refresher;
use crate::ui;

pub fn run(mut app: App, fetcher: Arc<dyn Fetcher>) -> Result<()> {
    let refresher = Refresher::new(fetcher);
    if app.config.general.refresh_on_start {
        app.refresh_queue.extend(app.db.feeds()?);
    }
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, &refresher);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, refresher: &Refresher) -> Result<()> {
    while !app.should_quit {
        for feed in app.refresh_queue.drain(..) {
            app.refreshing += 1;
            refresher.spawn(feed);
        }
        while let Ok(done) = refresher.rx.try_recv() {
            if let Err(e) = app.apply_fetch(&done.feed, done.result) {
                app.status = Some(format!("error: {e:#}"));
            }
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
