//! Rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap};

use crate::app::{Action, App, FeedRow, Field, Mode, PanelRow, View};
use crate::model::Entry;

const HIGHLIGHT: Style = Style::new()
    .bg(Color::DarkGray)
    .add_modifier(Modifier::BOLD);

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, app, header);
    // Borders take two rows.
    app.page_size = usize::from(body.height.saturating_sub(2)).max(1);

    match app.view().clone() {
        View::Dashboard => draw_entries(frame, app, body, "Inbox", true),
        View::Starred => draw_entries(frame, app, body, "Starred", true),
        View::Tag { name } => draw_entries(frame, app, body, &name, true),
        View::Feeds => draw_feeds(frame, app, body),
        View::Entries { feed_id } => {
            let title = app
                .feeds
                .iter()
                .find(|f| f.feed.id == feed_id)
                .map(|f| f.feed.title.clone())
                .unwrap_or_default();
            draw_entries(frame, app, body, &title, false);
        }
        View::Reader { .. } => draw_reader(frame, app, body),
        View::Search { query } => {
            draw_entries(frame, app, body, &format!("Search \"{query}\""), true);
        }
    }
    draw_footer(frame, app, footer);

    match &app.mode {
        Mode::Normal | Mode::Filter | Mode::Search(_) | Mode::RenameTag { .. } => {}
        Mode::Help => draw_help(frame, app),
        Mode::EntryTags { entry_id, selected } => draw_tags_panel(frame, app, *entry_id, *selected),
        Mode::AddEntryTag { entry_id, .. } => draw_tags_panel(frame, app, *entry_id, usize::MAX),
        Mode::Confirm { prompt, .. } => {
            let area = centered(frame.area(), 50, 5);
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new(format!("{prompt}\n\n[y]es / [n]o"))
                    .wrap(Wrap { trim: true })
                    .block(Block::bordered().title(" Confirm ").red()),
                area,
            );
        }
        Mode::Form(form) => {
            let area = centered(frame.area(), 70, 9);
            frame.render_widget(Clear, area);
            let title = if form.editing.is_some() {
                " Edit feed "
            } else {
                " Add feed "
            };
            let block = Block::bordered().title(title);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            let [url, name, tags, hint] = Layout::vertical([
                Constraint::Length(2),
                Constraint::Length(2),
                Constraint::Length(2),
                Constraint::Length(1),
            ])
            .areas(inner);
            let field = |label: &str, value: &str, focused: bool| {
                let style = if focused {
                    Style::new().yellow()
                } else {
                    Style::new()
                };
                Line::from(vec![
                    Span::styled(format!("{label:>6}: "), style.bold()),
                    Span::raw(value.to_string()),
                    Span::styled(if focused { "█" } else { "" }, style),
                ])
            };
            frame.render_widget(
                Paragraph::new(field("URL", &form.url, form.focus == Field::Url)),
                url,
            );
            frame.render_widget(
                Paragraph::new(field("Title", &form.title, form.focus == Field::Title)),
                name,
            );
            frame.render_widget(
                Paragraph::new(field("Tags", &form.tags, form.focus == Field::Tags)),
                tags,
            );
            frame.render_widget(
                Paragraph::new(
                    "Tab: next field  Enter: save  Esc: cancel  (tags: comma-separated, optional)",
                )
                .dim(),
                hint,
            );
        }
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let s = app.stats;
    let selected = match app.stack[0] {
        View::Dashboard => 0,
        View::Feeds => 1,
        _ => 2,
    };
    let tabs = Tabs::new(vec![
        format!("1 Dashboard ({})", s.inbox),
        format!("2 Feeds ({})", s.feeds),
        format!("3 Starred ({})", s.starred),
    ])
    .select(selected)
    .highlight_style(Style::new().bold().reversed());
    let [left, right] =
        Layout::horizontal([Constraint::Min(30), Constraint::Length(40)]).areas(area);
    frame.render_widget(tabs, left);
    let mut counts = format!(
        "unread {} · read {} · total {}",
        s.unread, s.read, s.entries
    );
    if !app.in_flight.is_empty() {
        counts = format!("⟳ {} · {counts}", app.in_flight.len());
    }
    frame.render_widget(Paragraph::new(counts).right_aligned().dim(), right);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let prompt = |label: &str, text: &str| {
        Line::from(vec![
            Span::styled(label.to_string(), Style::new().yellow().bold()),
            Span::raw(format!("{text}█")),
            Span::styled("   Enter: done  Esc: cancel", Style::new().dim()),
        ])
    };
    let text = match (&app.mode, &app.status) {
        (Mode::Filter, _) => prompt("/", &app.filter),
        (Mode::Search(q), _) => prompt("search (words, \"phrase\", prefix*): ", q),
        (Mode::AddEntryTag { name, .. }, _) => prompt("add tag: ", name),
        (Mode::RenameTag { name, .. }, _) => prompt("rename tag (empty removes): ", name),
        (_, Some(s)) => Line::from(s.clone()).yellow(),
        (_, None) => Line::from(footer_hints(app)).dim(),
    };
    frame.render_widget(Paragraph::new(text), area);
}

/// "j/k move  l open ..." for the current view, using the configured keys.
fn footer_hints(app: &App) -> String {
    use Action::*;
    let items: &[(&[Action], &str)] = match app.view() {
        View::Dashboard => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[NextUnread], "next unread"),
            (&[ToggleArchive, ArchiveAll], "archive/all"),
            (&[ToggleRead], "toggle read"),
            (&[Filter], "filter"),
            (&[Search], "search"),
            (&[RefreshAll], "refresh all"),
            (&[Help], "help"),
        ],
        View::Feeds => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[Add], "add"),
            (&[Edit], "edit"),
            (&[Delete], "delete"),
            (&[ToggleFold, ToggleFoldAll], "fold/all"),
            (&[Filter], "filter"),
            (&[Help], "help"),
        ],
        View::Entries { .. } => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[Back], "back"),
            (&[ToggleRead], "toggle read"),
            (&[MarkAllRead], "mark all"),
            (&[Filter], "filter"),
            (&[Help], "help"),
        ],
        View::Tag { .. } => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[Back], "back"),
            (&[ToggleRead], "toggle read"),
            (&[MarkAllRead], "mark tag read"),
            (&[Help], "help"),
        ],
        View::Search { .. } => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[Back], "back"),
            (&[Filter], "filter"),
            (&[Search], "new search"),
            (&[Help], "help"),
        ],
        View::Starred => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[ToggleStar], "unstar"),
            (&[Filter], "filter"),
            (&[Search], "search"),
            (&[Help], "help"),
        ],
        View::Reader { .. } => &[
            (&[Down, Up], "scroll"),
            (&[NextEntry, PrevEntry], "next/prev"),
            (&[NextUnread], "next unread"),
            (&[Back], "back"),
            (&[OpenLink], "open link"),
            (&[EditTags], "tags"),
            (&[ToggleArchive], "archive"),
            (&[ToggleRead], "toggle read"),
            (&[Help], "help"),
        ],
    };
    items
        .iter()
        .filter_map(|(actions, label)| {
            let keys: Vec<_> = actions.iter().filter_map(|a| app.keymap.hint(*a)).collect();
            (!keys.is_empty()).then(|| format!("{} {label}", keys.join("/")))
        })
        .collect::<Vec<_>>()
        .join("  ")
}

fn entry_item<'a>(app: &App, e: &'a Entry, show_feed: bool) -> ListItem<'a> {
    let date = e
        .published
        .map(|d| d.format(&app.config.ui.date_format).to_string())
        .unwrap_or_default();
    let marker = match (e.read, e.archived) {
        (false, _) => "● ",
        (true, false) => "  ",
        (true, true) => "✓ ",
    };
    let star = if e.starred { "★ " } else { "  " };
    let mut spans = vec![
        Span::styled(marker, Style::new().cyan()),
        Span::styled(star, Style::new().yellow()),
        Span::styled(format!("{date:<16} "), Style::new().dim()),
    ];
    if show_feed {
        spans.push(Span::styled(
            format!("{:<20.20} ", e.feed_title),
            Style::new().magenta(),
        ));
    }
    let title = Span::raw(e.title.as_str());
    spans.push(if e.read { title.dim() } else { title.bold() });
    for tag in &e.tags {
        spans.push(Span::styled(format!(" #{tag}"), Style::new().blue()));
    }
    if !e.suggested.is_empty() {
        spans.push(Span::styled(
            format!(" ~{}", e.suggested.len()),
            Style::new().dim(),
        ));
    }
    ListItem::new(Line::from(spans))
}

/// Title for a list block, showing the active filter if any.
fn list_title(app: &App, name: &str, count: usize) -> String {
    if app.filter.is_empty() {
        format!(" {name} ({count}) ")
    } else {
        format!(" {name} ({count}) /{} ", app.filter)
    }
}

fn draw_entries(frame: &mut Frame, app: &App, area: Rect, title: &str, show_feed: bool) {
    let block = Block::bordered().title(list_title(app, title, app.entries.len()));
    if app.entries.is_empty() {
        let msg = if !app.filter.is_empty() {
            format!(
                "No entries match the filter. {} clears it.",
                app.key_hint(Action::Back)
            )
        } else if matches!(app.view(), View::Search { .. }) {
            "No results.".to_string()
        } else if matches!(app.view(), View::Starred) {
            format!(
                "Nothing starred yet. Press {} on an entry to star it.",
                app.key_hint(Action::ToggleStar)
            )
        } else if app.feeds.is_empty() {
            format!(
                "No feeds yet. Press {} to add one.",
                app.key_hint(Action::Add)
            )
        } else {
            match app.view() {
                View::Dashboard => format!(
                    "Inbox empty. Press {} to refresh.",
                    app.key_hint(Action::RefreshAll)
                ),
                _ => format!(
                    "No entries yet. Press {} to refresh.",
                    app.key_hint(Action::Refresh)
                ),
            }
        };
        frame.render_widget(Paragraph::new(msg).dim().block(block), area);
        return;
    }
    let items: Vec<_> = app
        .entries
        .iter()
        .map(|e| entry_item(app, e, show_feed))
        .collect();
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(
        List::new(items).block(block).highlight_style(HIGHLIGHT),
        area,
        &mut state,
    );
}

fn draw_feeds(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(list_title(app, "Feeds", app.feeds.len()));
    if app.rows.is_empty() {
        let msg = if app.filter.is_empty() {
            format!(
                "No feeds yet. Press {} to add one.",
                app.key_hint(Action::Add)
            )
        } else {
            format!(
                "No feeds match the filter. {} clears it.",
                app.key_hint(Action::Back)
            )
        };
        frame.render_widget(Paragraph::new(msg).dim().block(block), area);
        return;
    }
    let counts = |unread: i64, total: i64| {
        [
            Span::styled(format!("{unread:>5} "), Style::new().cyan().bold()),
            Span::styled(format!("/{total:<5} "), Style::new().dim()),
        ]
    };
    let items: Vec<_> = app
        .rows
        .iter()
        .map(|row| {
            let mut spans = Vec::new();
            match row {
                FeedRow::Tag {
                    name,
                    unread,
                    total,
                    collapsed,
                } => {
                    spans.extend(counts(*unread, *total));
                    let arrow = if *collapsed { "▸" } else { "▾" };
                    spans.push(Span::styled(
                        format!("{arrow} {name}"),
                        Style::new().bold().blue(),
                    ));
                }
                FeedRow::Feed(s, tag) => {
                    spans.extend(counts(s.unread, s.total));
                    let indent = if tag.is_some() { "    " } else { "" };
                    spans.push(Span::raw(indent));
                    if s.feed.gone {
                        spans.push(Span::styled("✗ ", Style::new().red()));
                    }
                    spans.push(Span::raw(s.feed.title.clone()));
                    if let Some(err) = &s.feed.last_error {
                        spans.push(Span::styled(format!("  ⚠ {err}"), Style::new().red()));
                    }
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(
        List::new(items).block(block).highlight_style(HIGHLIGHT),
        area,
        &mut state,
    );
}

fn draw_reader(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(reader) = &app.reader else {
        return;
    };
    let entry = &reader.entry;
    let mut meta = Vec::new();
    if entry.starred {
        meta.push(Span::styled("★ ", Style::new().yellow()));
    }
    meta.push(Span::styled(
        entry.feed_title.clone(),
        Style::new().magenta(),
    ));
    if let Some(a) = &entry.author {
        meta.push(Span::raw(format!(" · {a}")));
    }
    if let Some(d) = entry.published {
        meta.push(Span::raw(format!(
            " · {}",
            d.format(&app.config.ui.date_format)
        )));
    }
    let mut lines = vec![
        Line::from(entry.title.clone()).bold(),
        Line::from(meta).dim(),
    ];
    if let Some(link) = &entry.link {
        lines.push(Line::from(link.clone()).blue().underlined());
    }
    if !entry.tags.is_empty() || !entry.suggested.is_empty() {
        let mut spans: Vec<Span> = entry
            .tags
            .iter()
            .map(|t| Span::styled(format!("#{t} "), Style::new().blue()))
            .collect();
        if !entry.suggested.is_empty() {
            spans.push(Span::styled(
                format!(
                    "suggested: {} ({} to review)",
                    entry.suggested.join(", "),
                    app.key_hint(Action::EditTags)
                ),
                Style::new().dim(),
            ));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines.extend(Text::raw(reader.text.clone()).lines);

    let width = app.config.ui.reader_width.saturating_add(2).min(area.width);
    let area = Rect {
        x: area.x + (area.width - width) / 2,
        width,
        ..area
    };
    // Clamp scrolling so the last line can reach the bottom but not beyond.
    // Wrapped height is estimated by character width, which is close enough
    // because html2text already wraps the body to `reader_width`.
    let inner = usize::from(width.saturating_sub(2).max(1));
    let height: usize = lines.iter().map(|l| l.width().div_ceil(inner).max(1)).sum();
    let max_scroll = height.saturating_sub(usize::from(area.height));
    app.scroll = app
        .scroll
        .min(u16::try_from(max_scroll).unwrap_or(u16::MAX));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(Block::new().borders(Borders::LEFT | Borders::RIGHT).dim()),
        area,
    );
}

/// The tags panel: the entry's tags, suggestions and feed tags. `selected`
/// out of range (while typing a new tag) highlights nothing.
fn draw_tags_panel(frame: &mut Frame, app: &App, entry_id: i64, selected: usize) {
    let rows = app.panel_rows(entry_id).unwrap_or_default();
    let title = app
        .db
        .entry(entry_id)
        .ok()
        .flatten()
        .map(|e| e.title)
        .unwrap_or_default();
    let mut lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let (mark, style, note) = match row {
                PanelRow::Tag(_, source) => ("✓", Style::new().blue(), source.as_str()),
                PanelRow::Suggested(_, source) => ("?", Style::new().yellow(), source.as_str()),
                PanelRow::Feed(_) => (" ", Style::new().dim(), "feed"),
            };
            let line = Line::from(vec![
                Span::styled(format!(" {mark} {}", row.tag()), style),
                Span::styled(format!("  ({note})"), Style::new().dim()),
            ]);
            if i == selected {
                line.patch_style(HIGHLIGHT)
            } else {
                line
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::from(" No tags yet.").dim());
    }
    lines.push(Line::default());
    lines.push(Line::from(" y accept  n reject/remove  A accept all  a add  Esc close").dim());
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let area = centered(frame.area(), 60, height);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(format!(" Tags: {title:.40} "))),
        area,
    );
}

fn draw_help(frame: &mut Frame, app: &App) {
    use Action::*;
    const HELP: &[(&[Action], &str)] = &[
        (&[Down], "down / scroll"),
        (&[Up], "up / scroll"),
        (&[Top, Bottom], "top / bottom"),
        (&[PageDown, PageUp], "page down / up"),
        (&[Open], "open"),
        (&[NextEntry, PrevEntry], "next / previous entry"),
        (
            &[NextUnread],
            "next unread (feed list: next feed with unread)",
        ),
        (&[Back], "back (clears a filter first)"),
        (&[NextTab], "next tab"),
        (
            &[GoDashboard, GoFeeds, GoStarred],
            "dashboard / feeds / starred",
        ),
        (&[Add], "add feed"),
        (&[Edit], "edit feed / rename tag"),
        (&[Delete], "delete feed"),
        (&[ToggleFold, ToggleFoldAll], "collapse / expand tag / all"),
        (&[Refresh, RefreshAll], "refresh / refresh all"),
        (&[ToggleRead], "toggle read"),
        (&[MarkAllRead], "mark feed / tag read"),
        (&[ToggleStar], "star / unstar entry"),
        (&[EditTags], "entry tags and suggestions"),
        (&[ToggleArchive, ArchiveAll], "archive entry / all in list"),
        (&[OpenLink], "open link in browser"),
        (&[Filter], "filter this list"),
        (&[Search], "search all entries"),
        (&[Quit], "back / quit"),
        (&[Help], "this help"),
    ];
    // One action: all its keys ("j, Down"). Several: first key of each ("g / G").
    let keys = |actions: &[Action]| -> String {
        if let [only] = actions {
            let all: Vec<_> = app
                .keymap
                .keys(*only)
                .iter()
                .map(|k| k.to_string())
                .collect();
            all.join(", ")
        } else {
            let first: Vec<_> = actions
                .iter()
                .map(|a| app.keymap.hint(*a).unwrap_or_else(|| "-".into()))
                .collect();
            first.join(" / ")
        }
    };
    let rows: Vec<(String, &str)> = HELP
        .iter()
        .map(|(a, desc)| {
            let k = keys(a);
            (if k.is_empty() { "(unbound)".into() } else { k }, *desc)
        })
        .collect();
    let key_width = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, desc)| {
            Line::from(vec![
                Span::styled(format!(" {k:>key_width$}  "), Style::new().yellow()),
                Span::raw(*desc),
            ])
        })
        .collect();
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 3;
    let area = centered(frame.area(), width.max(40), HELP.len() as u16 + 2);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" Keys (any key to close) ")),
        area,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::feed::{SAMPLE_RSS, TEST_URL, parse};
    use crate::plugin::Registry;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App) -> String {
        screen_sized(app, 20)
    }

    fn screen_sized(app: &mut App, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(100, height)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn hints_follow_configured_keys() {
        let mut config = Config::default();
        config.keys.insert("down".into(), vec!["x".into()]);
        config.keys.insert("help".into(), vec!["F1".into()]);
        config.keys.insert("search".into(), vec![]);
        let db = Db::open_in_memory().unwrap();
        let mut app = App::new(db, Registry::default(), config).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("x/k move"), "{s}");
        assert!(s.contains("F1 help"), "{s}");
        assert!(!s.contains("search"), "unbound actions are left out: {s}");

        app.perform(crate::app::Action::Help).unwrap();
        let s = screen_sized(&mut app, 30);
        assert!(s.contains("x  down / scroll"), "{s}");
        assert!(s.contains("(unbound)  search all entries"), "{s}");
    }

    #[test]
    fn renders_every_view() {
        let db = Db::open_in_memory().unwrap();
        let mut app = App::new(db, Registry::default(), Config::default()).unwrap();
        assert!(screen(&mut app).contains("No feeds yet"));

        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(
            &feed,
            Ok(crate::feed::Response::ok(
                &feed.url,
                parse(SAMPLE_RSS.as_bytes(), TEST_URL).unwrap(),
            )),
        )
        .unwrap();
        let s = screen(&mut app);
        assert!(s.contains("First post"), "{s}");
        assert!(s.contains("Sample Feed"));

        app.perform(crate::app::Action::Open).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("Hello"), "{s}");

        // `G` scrolls to the end, clamped so the text is still on screen.
        app.perform(crate::app::Action::Bottom).unwrap();
        screen(&mut app);
        assert!(
            app.scroll < 20,
            "scroll clamped to content, got {}",
            app.scroll
        );

        app.perform(crate::app::Action::Help).unwrap();
        assert!(screen(&mut app).contains("Keys"));
        app.mode = Mode::Normal;

        // Tags in the reader, the list and the panel.
        let id = app.reader.as_ref().unwrap().entry.id;
        app.db
            .set_entry_tag(
                id,
                "rust",
                crate::model::TagState::Accepted,
                crate::model::TagSource::User,
            )
            .unwrap();
        app.db
            .set_entry_tag(
                id,
                "news",
                crate::model::TagState::Suggested,
                crate::model::TagSource::Category,
            )
            .unwrap();
        app.reload().unwrap();
        let s = screen(&mut app);
        assert!(s.contains("#rust"), "{s}");
        assert!(s.contains("suggested: news (t to review)"), "{s}");
        app.perform(crate::app::Action::EditTags).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("✓ rust"), "{s}");
        assert!(s.contains("? news"), "{s}");
        app.mode = Mode::Normal;
        app.perform(crate::app::Action::Back).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("#rust ~1"), "{s}");
        for tag in ["rust", "news"] {
            app.db
                .set_entry_tag(
                    id,
                    tag,
                    crate::model::TagState::Rejected,
                    crate::model::TagSource::User,
                )
                .unwrap();
        }
        app.perform(crate::app::Action::Open).unwrap();
        app.mode = Mode::Normal;

        app.perform(crate::app::Action::GoFeeds).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("Feeds (1)"), "{s}");

        app.db.set_feed_tags(feed.id, &["Tech".into()]).unwrap();
        app.reload().unwrap();
        let s = screen(&mut app);
        assert!(s.contains("▾ Tech"), "{s}");
        app.db.set_collapsed("Tech", true).unwrap();
        app.reload().unwrap();
        let s = screen(&mut app);
        assert!(s.contains("▸ Tech"), "{s}");
        assert_eq!(app.rows.len(), 1, "collapsed feeds hidden: {s}");
        app.db.set_collapsed("Tech", false).unwrap();

        let empty = app.db.add_feed("https://empty.example/rss", "AAA").unwrap();
        app.reload().unwrap();
        app.selected = app
            .rows
            .iter()
            .position(|r| matches!(r, FeedRow::Feed(s, _) if s.feed.id == empty.id))
            .unwrap();
        app.perform(crate::app::Action::Open).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("No entries yet"), "{s}");
        assert!(!s.contains("Inbox empty"), "{s}");
        app.perform(crate::app::Action::Back).unwrap();
        app.db.delete_feed(empty.id).unwrap();
        app.reload().unwrap();

        app.perform(crate::app::Action::Filter).unwrap();
        app.filter = "nomatch".into();
        app.reload().unwrap();
        let s = screen(&mut app);
        assert!(s.contains("/nomatch"), "{s}");
        assert!(s.contains("No feeds match"), "{s}");
        app.mode = Mode::Normal;
        app.filter.clear();

        app.perform(crate::app::Action::Add).unwrap();
        assert!(screen(&mut app).contains("Add feed"));
    }
}
