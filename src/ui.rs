//! Rendering.

use std::sync::LazyLock;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Tabs, Wrap,
};
use regex::Regex;

use crate::app::{Action, App, FeedRow, Field, Mode, PanelRow, Prompt, View};
use crate::model::Entry;
use crate::theme::Theme;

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
        View::Tags => draw_tags(frame, app, body),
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
    if matches!(app.mode, Mode::Help { .. }) {
        draw_help(frame, app);
    }

    match &app.mode {
        Mode::Normal | Mode::Help { .. } => {}
        Mode::Prompt { kind, .. } => {
            if let Prompt::AddEntryTag { entry_id, .. } = kind {
                draw_tags_panel(frame, app, *entry_id, usize::MAX);
            }
        }
        Mode::EntryTags { entry_id, selected } => draw_tags_panel(frame, app, *entry_id, *selected),
        Mode::Confirm { prompt, .. } => {
            let area = centered(frame.area(), 50, 5);
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new(format!("{prompt}\n\n[y]es / [n]o"))
                    .wrap(Wrap { trim: true })
                    .block(Block::bordered().title(" Confirm ").style(app.theme.error)),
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
                let style = if focused { app.theme.key } else { Style::new() };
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
                .style(app.theme.muted),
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
        View::Tags => 3,
        _ => 2,
    };
    let tabs = Tabs::new(vec![
        format!("1 Dashboard ({})", s.inbox),
        format!("2 Feeds ({})", s.feeds),
        format!("3 Starred ({})", s.starred),
        "4 Tags".to_string(),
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
    frame.render_widget(
        Paragraph::new(counts)
            .right_aligned()
            .style(app.theme.muted),
        right,
    );
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let prompt = |label: &str, text: &str| {
        Line::from(vec![
            Span::styled(label.to_string(), app.theme.key.bold()),
            Span::raw(format!("{text}█")),
            Span::styled("   Enter: done  Esc: cancel", app.theme.muted),
        ])
    };
    let text = match (&app.mode, &app.status) {
        (Mode::Prompt { kind, text }, _) => prompt(
            match kind {
                Prompt::Filter => "/",
                Prompt::Search => "search (words, \"phrase\", prefix*): ",
                Prompt::AddEntryTag { .. } => "add tag: ",
                Prompt::RenameTag { .. } => "rename tag (empty removes it everywhere): ",
            },
            text,
        ),
        (_, Some(s)) => Line::from(s.clone()).style(app.theme.key),
        (_, None) => Line::from(footer_hints(app)).style(app.theme.muted),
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
        View::Tags => &[
            (&[Down, Up], "move"),
            (&[Open], "open"),
            (&[Edit], "rename"),
            (&[ToggleMute], "mute"),
            (&[CycleSort], "sort"),
            (&[MarkAllRead], "mark read"),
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
            (&[MarkAllRead], "mark all"),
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
    let t = &app.theme;
    let mut spans = vec![
        Span::styled(marker, t.accent),
        Span::styled(star, t.key),
        Span::styled(format!("{date:<16} "), t.muted),
    ];
    if show_feed {
        spans.push(Span::styled(format!("{:<20.20} ", e.feed_title), t.feed));
    }
    let title = if e.read { t.muted } else { t.title };
    spans.push(Span::styled(e.title.as_str(), title));
    for tag in &e.tags {
        spans.push(Span::styled(format!(" #{tag}"), t.tag));
    }
    if !e.suggested.is_empty() {
        spans.push(Span::styled(format!(" ~{}", e.suggested.len()), t.muted));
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
        frame.render_widget(
            Paragraph::new(msg).style(app.theme.muted).block(block),
            area,
        );
        return;
    }
    let items: Vec<_> = app
        .entries
        .iter()
        .map(|e| entry_item(app, e, show_feed))
        .collect();
    render_list(frame, app, area, List::new(items).block(block));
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
        frame.render_widget(
            Paragraph::new(msg).style(app.theme.muted).block(block),
            area,
        );
        return;
    }
    let counts = |unread: i64, total: i64| {
        [
            Span::styled(format!("{unread:>5} "), app.theme.accent.bold()),
            Span::styled(format!("/{total:<5} "), app.theme.muted),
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
                        app.theme.tag.bold(),
                    ));
                }
                FeedRow::Feed(s, tag) => {
                    spans.extend(counts(s.unread, s.total));
                    let indent = if tag.is_some() { "    " } else { "" };
                    spans.push(Span::raw(indent));
                    if s.feed.gone {
                        spans.push(Span::styled("✗ ", app.theme.error));
                    }
                    spans.push(Span::raw(s.feed.title.clone()));
                    if let Some(err) = &s.feed.last_error {
                        spans.push(Span::styled(format!("  ⚠ {err}"), app.theme.error));
                    }
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    render_list(frame, app, area, List::new(items).block(block));
}

/// The Tags tab: each tag with its counts, how many feeds have it, and how
/// automatic tagging went (removed out of applied, and whether it is now
/// only suggested).
fn draw_tags(frame: &mut Frame, app: &App, area: Rect) {
    let name = format!("Tags by {}", app.tag_sort.label());
    let block = Block::bordered().title(list_title(app, &name, app.tags.len()));
    if app.tags.is_empty() {
        let msg = if app.filter.is_empty() {
            "No tags yet. Tag feeds with the Tags field (Feeds tab), or wait for \
             entries to be tagged."
                .to_string()
        } else {
            format!(
                "No tags match the filter. {} clears it.",
                app.key_hint(Action::Back)
            )
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(app.theme.muted)
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }
    let width = app
        .tags
        .iter()
        .map(|t| t.summary.name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(10, 30);
    let items: Vec<_> = app
        .tags
        .iter()
        .map(|t| {
            let mut spans = vec![
                Span::styled(format!("{:>5} ", t.summary.unread), app.theme.accent.bold()),
                Span::styled(format!("/{:<5} ", t.summary.total), app.theme.muted),
                Span::styled(format!("{:<width$.width$} ", t.summary.name), app.theme.tag),
            ];
            let mut notes = Vec::new();
            match t.feeds {
                0 => {}
                1 => notes.push("1 feed".to_string()),
                n => notes.push(format!("{n} feeds")),
            }
            if t.auto.applied > 0 {
                notes.push(format!("removed {}/{}", t.auto.removed, t.auto.applied));
            }
            spans.push(Span::styled(notes.join(" · "), app.theme.muted));
            if t.muted {
                spans.push(Span::styled("  muted", app.theme.key));
            } else if t.auto.demoted() {
                spans.push(Span::styled("  suggested only", app.theme.key));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    render_list(frame, app, area, List::new(items).block(block));
}

fn draw_reader(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(reader) = &app.reader else {
        return;
    };
    let t = &app.theme;
    let ui = &app.config.ui;
    let entry = &reader.entry;
    let mut meta = Vec::new();
    if entry.starred {
        meta.push(Span::styled("★ ", t.key));
    }
    meta.push(Span::styled(entry.feed_title.clone(), t.feed));
    if let Some(a) = &entry.author {
        meta.push(Span::styled(format!(" · {a}"), t.muted));
    }
    if let Some(d) = entry.published {
        meta.push(Span::styled(
            format!(" · {}", d.format(&ui.date_format)),
            t.muted,
        ));
    }
    let mut lines = vec![
        Line::from(Span::styled(entry.title.clone(), t.title)),
        Line::from(meta),
    ];
    if let Some(link) = &entry.link {
        lines.push(Line::from(Span::styled(link.clone(), t.link)));
    }
    if !entry.tags.is_empty() || !entry.suggested.is_empty() {
        let mut spans: Vec<Span> = entry
            .tags
            .iter()
            .map(|tag| Span::styled(format!("#{tag} "), t.tag))
            .collect();
        if !entry.suggested.is_empty() {
            spans.push(Span::styled(
                format!(
                    "suggested: {} ({} to review)",
                    entry.suggested.join(", "),
                    app.key_hint(Action::EditTags)
                ),
                t.muted,
            ));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines.extend(body_lines(&reader.text, t, ui.line_spacing));

    let padding = ui.reader_padding;
    // Text, padding on both sides, and the two borders.
    let width = ui
        .reader_width
        .saturating_add(padding.saturating_mul(2))
        .saturating_add(2)
        .min(area.width);
    let area = Rect {
        x: area.x + (area.width - width) / 2,
        width,
        ..area
    };
    let block = Block::new()
        .borders(Borders::LEFT | Borders::RIGHT)
        .border_style(t.border)
        .padding(Padding::horizontal(padding));
    // Clamp scrolling so the last line can reach the bottom but not beyond.
    // Wrapped height is estimated by character width, which is close enough
    // because html2text already wraps the body to `reader_width`.
    let inner = usize::from(block.inner(area).width.max(1));
    let height: usize = lines.iter().map(|l| l.width().div_ceil(inner).max(1)).sum();
    let max_scroll = height.saturating_sub(usize::from(area.height));
    app.scroll = app
        .scroll
        .min(u16::try_from(max_scroll).unwrap_or(u16::MAX));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(block),
        area,
    );
}

/// `[link text][1]` in html2text's output.
static LINK_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\[\]]*\]\[\d+\]").expect("valid"));
/// `[1]: https://...` in the link list at the end.
static LINK_NOTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\d+\]: ").expect("valid"));

/// The entry body as styled lines: links and their footnotes in the link
/// style, and `spacing - 1` blank rows after each line.
fn body_lines<'a>(text: &'a str, t: &Theme, spacing: u16) -> Vec<Line<'a>> {
    let mut out = Vec::new();
    for line in text.lines() {
        out.push(if LINK_NOTE.is_match(line) {
            Line::from(Span::styled(line, t.link))
        } else {
            let mut spans = Vec::new();
            let mut last = 0;
            for m in LINK_REF.find_iter(line) {
                if m.start() > last {
                    spans.push(Span::styled(&line[last..m.start()], t.text));
                }
                spans.push(Span::styled(m.as_str(), t.link));
                last = m.end();
            }
            if last < line.len() || spans.is_empty() {
                spans.push(Span::styled(&line[last..], t.text));
            }
            Line::from(spans)
        });
        for _ in 1..spacing {
            out.push(Line::default());
        }
    }
    out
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
    let t = &app.theme;
    let mut lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let (mark, style, note) = match row {
                PanelRow::Tag(_, source) => ("✓", t.tag, source.as_str()),
                PanelRow::Auto(_, source) => ("+", t.tag, source.as_str()),
                PanelRow::Suggested(_, source) => ("?", t.key, source.as_str()),
                PanelRow::Feed(_) => (" ", t.muted, "feed"),
            };
            let line = Line::from(vec![
                Span::styled(format!(" {mark} {}", row.tag()), style),
                Span::styled(format!("  ({note})"), t.muted),
            ]);
            if i == selected {
                line.patch_style(t.highlight)
            } else {
                line
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::from(" No tags yet.").style(t.muted));
    }
    lines.push(Line::default());
    lines.push(Line::from(" ✓ yours  + automatic  ? suggested").style(t.muted));
    lines.push(
        Line::from(" y accept/keep  n reject/remove  A all  a add  Esc close").style(t.muted),
    );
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

fn draw_help(frame: &mut Frame, app: &mut App) {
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
            &[GoDashboard, GoFeeds, GoStarred, GoTags],
            "dashboard / feeds / starred / tags",
        ),
        (&[Add], "add feed"),
        (&[Edit], "edit feed / rename tag"),
        (&[Delete], "delete feed"),
        (&[ToggleFold, ToggleFoldAll], "collapse / expand tag / all"),
        (&[ToggleMute], "mute / unmute tag (Tags tab)"),
        (&[CycleSort], "sort tags (Tags tab)"),
        (&[Refresh, RefreshAll], "refresh / refresh all"),
        (&[ToggleRead], "toggle read"),
        (&[MarkAllRead], "mark feed / tag / list read"),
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
                Span::styled(format!(" {k:>key_width$}  "), app.theme.key),
                Span::raw(*desc),
            ])
        })
        .collect();
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 3;
    let height = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let area = centered(frame.area(), width.max(40), height.saturating_add(2));
    // Scrolls when the terminal is too short for the whole list.
    let max = height.saturating_sub(area.height.saturating_sub(2));
    let scroll = match &mut app.mode {
        Mode::Help { scroll } => {
            *scroll = (*scroll).min(max);
            *scroll
        }
        _ => 0,
    };
    let title = if max > 0 {
        format!(
            " Keys ({}/{} scroll, any other key closes) ",
            app.key_hint(Down),
            app.key_hint(Up)
        )
    } else {
        " Keys (any key to close) ".to_string()
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

/// Draw a list with the cursor highlighted, scrolled from where it was last
/// frame (just enough to keep the cursor on screen).
fn render_list(frame: &mut Frame, app: &App, area: Rect, list: List) {
    let mut state = ListState::default()
        .with_selected(Some(app.selected))
        .with_offset(app.list_offset.get());
    frame.render_stateful_widget(list.highlight_style(app.theme.highlight), area, &mut state);
    app.list_offset.set(state.offset());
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
    use ratatui::style::Modifier;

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
    fn renders_the_tags_tab() {
        use crate::model::{TagSource, TagState};
        let db = Db::open_in_memory().unwrap();
        let mut app = App::new(db, Registry::default(), Config::default()).unwrap();
        app.perform(crate::app::Action::GoTags).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("4 Tags") && s.contains("No tags yet"), "{s}");

        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(
            &feed,
            Ok(crate::feed::Response::ok(
                &feed.url,
                parse(SAMPLE_RSS.as_bytes(), TEST_URL).unwrap(),
            )),
        )
        .unwrap();
        app.db.set_feed_tags(feed.id, &["Tech".into()]).unwrap();
        let ids: Vec<i64> = app
            .db
            .entries_for_feed(feed.id)
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        app.db
            .set_entry_tag(ids[0], "go", TagState::Auto, TagSource::Category)
            .unwrap();
        app.db
            .set_entry_tag(ids[1], "go", TagState::Rejected, TagSource::Category)
            .unwrap();
        app.db.set_tag_muted("go", true).unwrap();
        app.reload().unwrap();
        app.status = None;
        let s = screen(&mut app);
        assert!(s.contains("Tags by name (2)"), "{s}");
        assert!(s.contains("1 feed"), "{s}");
        assert!(s.contains("removed 1/1") && s.contains("muted"), "{s}");
        assert!(s.contains("i mute") && s.contains("S sort"), "{s}");

        // The panel marks automatic tags.
        app.db.set_tag_muted("go", false).unwrap();
        app.db
            .set_entry_tag(ids[0], "go", TagState::Auto, TagSource::Category)
            .unwrap();
        app.perform(crate::app::Action::GoDashboard).unwrap();
        app.selected = app.entries.iter().position(|e| e.id == ids[0]).unwrap();
        app.perform(crate::app::Action::EditTags).unwrap();
        let s = screen(&mut app);
        assert!(s.contains("+ go") && s.contains("(category)"), "{s}");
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

    /// An app with the sample feed's first entry open in the reader.
    fn reader_app(config: Config) -> App {
        let db = Db::open_in_memory().unwrap();
        let mut app = App::new(db, Registry::default(), config).unwrap();
        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(
            &feed,
            Ok(crate::feed::Response::ok(
                &feed.url,
                parse(SAMPLE_RSS.as_bytes(), TEST_URL).unwrap(),
            )),
        )
        .unwrap();
        app.perform(crate::app::Action::Open).unwrap();
        app
    }

    #[test]
    fn reader_body_is_not_dimmed_and_is_padded() {
        let mut app = reader_app(Config::default());
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let y = (0..20)
            .find(|&y| (0..100).any(|x| buf[(x, y)].symbol() == "H"))
            .expect("body on screen");
        let x = (0..100).find(|&x| buf[(x, y)].symbol() == "H").unwrap();
        let cell = &buf[(x, y)];
        assert!(!cell.modifier.contains(Modifier::DIM), "{cell:?}");
        // 78 columns of text + 2 padding each side + 2 borders, centred.
        let left = (100 - 84) / 2;
        assert_eq!(buf[(left, y)].symbol(), "│");
        assert_eq!(x, left + 1 + 2, "text starts after the padding");
    }

    #[test]
    fn line_spacing_adds_blank_rows() {
        let mut config = Config::default();
        config.ui.line_spacing = 2;
        let mut app = reader_app(config);
        app.reader.as_mut().unwrap().text = "one\ntwo".into();
        let s = screen(&mut app);
        let rows: Vec<&str> = s.lines().collect();
        let one = rows.iter().position(|r| r.contains("one")).unwrap();
        assert!(!rows[one + 1].contains("two"), "{s}");
        assert!(rows[one + 2].contains("two"), "{s}");
    }

    #[test]
    fn links_and_footnotes_use_the_link_style() {
        let t = Theme::default();
        let text = "Read [the docs][1] now.\n\n[1]: https://example.com/docs";
        let lines = body_lines(text, &t, 1);
        let styled: Vec<(&str, Style)> = lines[0]
            .spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style))
            .collect();
        assert_eq!(
            styled,
            vec![
                ("Read ", t.text),
                ("[the docs][1]", t.link),
                (" now.", t.text)
            ]
        );
        assert_eq!(lines[1].spans[0].content, "");
        assert_eq!(lines[2].spans[0].style, t.link);
        // Brackets that aren't links are left alone.
        assert_eq!(body_lines("a [b] c", &t, 1)[0].spans[0].style, t.text);
    }

    #[test]
    fn lists_scroll_only_when_the_cursor_leaves_the_screen() {
        let db = Db::open_in_memory().unwrap();
        let mut app = App::new(db, Registry::default(), Config::default()).unwrap();
        let feed = app.db.add_feed(TEST_URL, "").unwrap();
        let items: String = (0..30)
            .map(|i| format!("<item><guid>g{i}</guid><title>item {i}</title></item>"))
            .collect();
        let xml = format!("<rss version=\"2.0\"><channel><title>t</title>{items}</channel></rss>");
        let parsed = parse(xml.as_bytes(), TEST_URL).unwrap();
        app.apply_fetch(&feed, Ok(crate::feed::Response::ok(TEST_URL, parsed)))
            .unwrap();
        for _ in 0..15 {
            app.perform(Action::Down).unwrap();
            screen_sized(&mut app, 12);
        }
        let offset = app.list_offset.get();
        assert!(offset > 0);
        // Moving up within the screen doesn't scroll.
        app.perform(Action::Up).unwrap();
        screen_sized(&mut app, 12);
        assert_eq!(app.list_offset.get(), offset);
        // A different view starts at the top.
        app.perform(Action::GoFeeds).unwrap();
        assert_eq!(app.list_offset.get(), 0);
    }

    #[test]
    fn help_scrolls_on_short_terminals() {
        let mut app = App::new(
            Db::open_in_memory().unwrap(),
            Registry::default(),
            Config::default(),
        )
        .unwrap();
        app.perform(Action::Help).unwrap();
        let s = screen_sized(&mut app, 12);
        assert!(s.contains("j/k scroll"), "{s}");
        assert!(s.contains("down / scroll"), "{s}");
        app.handle_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::End,
        ));
        let s = screen_sized(&mut app, 12);
        assert!(s.contains("this help"), "the last row shows: {s}");
        let Mode::Help { scroll } = app.mode else {
            panic!()
        };
        assert!(scroll < 40, "clamped to the list: {scroll}");
    }
}
