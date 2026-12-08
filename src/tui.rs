//! Terminal event loop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use ratatui::DefaultTerminal;
use ratatui::backend::Backend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Hyperlink};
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
    let mut links = Overlay::default();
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

        let frame = terminal.draw(|f| ui::draw(f, app))?;
        if app.config.ui.hyperlinks {
            let shown = Overlay::new(frame.buffer, &app.hyperlinks);
            if shown != links {
                let cells = shown.cells_replacing(&links, frame.buffer);
                links = shown;
                let backend = terminal.backend_mut();
                backend.draw(cells.iter().map(|(x, y, c)| (*x, *y, c)))?;
                Backend::flush(backend)?;
            }
        }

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

/// The reader's links as made clickable on screen. ratatui can't draw OSC 8
/// hyperlinks itself (it would count the escape sequence as text), so they
/// are written over the cells it drew, with the same text and style.
#[derive(Debug, Default, PartialEq)]
struct Overlay {
    area: Rect,
    links: Vec<Hyperlink>,
    /// The drawn cells under the links, so a change of text under an
    /// unchanged link is noticed too.
    cells: Vec<Cell>,
}

impl Overlay {
    fn new(buf: &Buffer, links: &[Hyperlink]) -> Self {
        let cells = links
            .iter()
            .flat_map(|l| link_cells(buf, l))
            .map(|(_, _, c)| c)
            .collect();
        Self {
            area: buf.area,
            links: links.to_vec(),
            cells,
        }
    }

    /// The cells to write to go from `old` to this: `old`'s links written
    /// plainly (a terminal keeps a cell's link until it is rewritten), then
    /// this overlay's links wrapped in OSC 8.
    fn cells_replacing(&self, old: &Overlay, buf: &Buffer) -> Vec<(u16, u16, Cell)> {
        let mut out: Vec<(u16, u16, Cell)> = Vec::new();
        if old.area == buf.area {
            for link in &old.links {
                out.extend(link_cells(buf, link));
            }
        }
        for link in &self.links {
            let mut cells = link_cells(buf, link);
            if let Some((_, _, first)) = cells.first_mut() {
                let open = format!("\x1b]8;id=dear-{};{}\x1b\\", link.id, link.url);
                first.set_symbol(&format!("{open}{}", first.symbol()));
            }
            if let Some((_, _, last)) = cells.last_mut() {
                last.set_symbol(&format!("{}\x1b]8;;\x1b\\", last.symbol()));
            }
            out.extend(cells);
        }
        out
    }
}

/// The drawn cells under `link`, skipping the blank halves of wide
/// characters.
fn link_cells(buf: &Buffer, link: &Hyperlink) -> Vec<(u16, u16, Cell)> {
    let mut out = Vec::new();
    let end = link.x.saturating_add(link.width);
    let mut x = link.x;
    while x < end {
        let Some(cell) = buf.cell((x, link.y)) else {
            break;
        };
        out.push((x, link.y, cell.clone()));
        x += u16::try_from(cell.symbol().width().max(1)).unwrap_or(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn link(x: u16, width: u16) -> Hyperlink {
        Hyperlink {
            x,
            y: 0,
            width,
            id: 3,
            url: "https://example.com/".into(),
        }
    }

    #[test]
    fn links_are_wrapped_in_osc8_and_old_ones_rewritten() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        buf.set_string(0, 0, "ab日cd", Style::new().cyan());
        let none = Overlay::default();
        let shown = Overlay::new(&buf, &[link(1, 4)]);
        let cells = shown.cells_replacing(&none, &buf);
        let symbols: Vec<(u16, &str)> = cells.iter().map(|(x, _, c)| (*x, c.symbol())).collect();
        assert_eq!(
            symbols,
            vec![
                (1, "\x1b]8;id=dear-3;https://example.com/\x1b\\b"),
                (2, "日"),
                (4, "c\x1b]8;;\x1b\\"),
            ],
            "the wide character's second half is skipped"
        );
        assert!(
            cells
                .iter()
                .all(|(_, _, c)| c.fg == ratatui::style::Color::Cyan)
        );
        assert_eq!(Overlay::new(&buf, &[link(1, 4)]), shown, "unchanged");

        // Moving the link rewrites where it was, then writes it again.
        let moved = Overlay::new(&buf, &[link(0, 1)]);
        let cells = moved.cells_replacing(&shown, &buf);
        let symbols: Vec<(u16, &str)> = cells.iter().map(|(x, _, c)| (*x, c.symbol())).collect();
        assert_eq!(
            symbols,
            vec![
                (1, "b"),
                (2, "日"),
                (4, "c"),
                (
                    0,
                    "\x1b]8;id=dear-3;https://example.com/\x1b\\a\x1b]8;;\x1b\\"
                ),
            ]
        );
    }
}
