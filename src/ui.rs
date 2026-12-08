//! Rendering.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Tabs, Wrap,
};
use regex::Regex;
use unicode_width::UnicodeWidthChar;

use crate::app::{Action, App, FeedRow, Field, Hyperlink, Mode, PanelRow, Prompt, View};
use crate::feed::is_web_url;
use crate::model::Entry;
use crate::theme::Theme;

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    app.hyperlinks.clear();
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
    // Popups cover the reader; keep links only where they are drawn.
    if app.mode != Mode::Normal {
        app.hyperlinks.clear();
    }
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
        (_, None) if !app.merging.is_empty() => Line::from(format!(
            "merging {}: {} marks more, {} merges into the tag under the cursor, {} cancels",
            app.merging.join(", "),
            app.key_hint(Action::MergeTag),
            app.key_hint(Action::Open),
            app.key_hint(Action::Back),
        ))
        .style(app.theme.key),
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
            (&[MergeTag], "merge"),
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
            if app.merging.contains(&t.summary.name) {
                spans.push(Span::styled("  marked to merge", app.theme.key.bold()));
            }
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
    let mut urls = Vec::new();
    let mut text = vec![
        styled_chars(&entry.title, t.title, None),
        meta.iter()
            .flat_map(|s| styled_chars(&s.content, s.style, None))
            .collect(),
    ];
    if let Some(link) = &entry.link {
        let id = add_url(&mut urls, link);
        text.push(styled_chars(link, t.link, id));
    }
    if !entry.tags.is_empty() || !entry.suggested.is_empty() {
        let mut line: Vec<StyledChar> = entry
            .tags
            .iter()
            .flat_map(|tag| styled_chars(&format!("#{tag} "), t.tag, None))
            .collect();
        if !entry.suggested.is_empty() {
            line.extend(styled_chars(
                &format!(
                    "suggested: {} ({} to review)",
                    entry.suggested.join(", "),
                    app.key_hint(Action::EditTags)
                ),
                t.muted,
                None,
            ));
        }
        text.push(line);
    }
    text.push(Vec::new());
    text.extend(body_chars(&reader.text, t, ui.line_spacing, &mut urls));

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
    // Wrapped here rather than by `Paragraph`, so every row is known: the
    // scroll limit is exact and links can be made clickable where they are.
    let inner = block.inner(area);
    let rows: Vec<&[StyledChar]> = text
        .iter()
        .flat_map(|line| wrap(line, usize::from(inner.width.max(1))))
        .collect();
    // Clamp scrolling so the last line can reach the bottom but not beyond.
    let max_scroll = rows.len().saturating_sub(usize::from(inner.height));
    app.scroll = app
        .scroll
        .min(u16::try_from(max_scroll).unwrap_or(u16::MAX));
    let mut lines = Vec::new();
    for (y, row) in (inner.y..inner.bottom()).zip(rows.iter().skip(usize::from(app.scroll))) {
        lines.push(row_line(row));
        let mut x = inner.x;
        for run in row.chunk_by(|a, b| a.link == b.link) {
            let w: u16 = run.iter().map(|c| c.width).sum();
            if let Some(id) = run[0].link {
                app.hyperlinks.push(Hyperlink {
                    x,
                    y,
                    width: w,
                    id,
                    url: urls[id].clone(),
                });
            }
            x += w;
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// A character of the reader's text, with its style and the link (an index
/// into the reader's URLs) it belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StyledChar {
    c: char,
    width: u16,
    style: Style,
    link: Option<usize>,
}

fn styled_chars(s: &str, style: Style, link: Option<usize>) -> Vec<StyledChar> {
    s.chars()
        .map(|c| StyledChar {
            c,
            width: c.width().map_or(0, |w| u16::try_from(w).unwrap_or(0)),
            style,
            link,
        })
        .collect()
}

/// Add `url` to the reader's links if the terminal may be handed it: web
/// links only (they come from feeds), and nothing that could end the
/// escape sequence early.
fn add_url(urls: &mut Vec<String>, url: &str) -> Option<usize> {
    if !is_web_url(url) || !url.chars().all(|c| c.is_ascii_graphic()) {
        return None;
    }
    urls.push(url.to_string());
    Some(urls.len() - 1)
}

/// Split `line` into rows at most `width` columns wide: after a space
/// where possible (a space at the break is dropped), anywhere in a word
/// longer than a row (which doesn't move to a row of its own first). An
/// empty line is one empty row.
fn wrap(line: &[StyledChar], width: usize) -> Vec<&[StyledChar]> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = 0;
    // Where the row could break: just after its last space.
    let mut after_space = None;
    for (i, ch) in line.iter().enumerate() {
        let w = usize::from(ch.width);
        if used + w > width && i > start {
            if ch.c == ' ' {
                rows.push(&line[start..i]);
                start = i + 1;
                used = 0;
                after_space = None;
                continue;
            }
            let word_fits = |b: usize| {
                let word = line[b..].iter().take_while(|c| c.c != ' ');
                word.map(|c| usize::from(c.width)).sum::<usize>() <= width
            };
            let cut = after_space
                .filter(|&b| b > start && word_fits(b))
                .unwrap_or(i);
            rows.push(&line[start..cut]);
            start = cut;
            used = line[cut..i].iter().map(|c| usize::from(c.width)).sum();
            after_space = None;
        }
        used += w;
        if ch.c == ' ' {
            after_space = Some(i + 1);
        }
    }
    if start < line.len() || rows.is_empty() {
        rows.push(&line[start.min(line.len())..]);
    }
    rows
}

fn row_line(row: &[StyledChar]) -> Line<'static> {
    Line::from(
        row.chunk_by(|a, b| a.style == b.style)
            .map(|run| Span::styled(run.iter().map(|c| c.c).collect::<String>(), run[0].style))
            .collect::<Vec<_>>(),
    )
}

/// `[link text][1]` in html2text's output (the text may wrap onto the next
/// line).
static LINK_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\[\]]*\]\[(\d+)\]").expect("valid"));
/// `[1]: https://...` in the link list at the end.
static LINK_NOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(\d+)\]: (.*)$").expect("valid"));

/// The entry body, one `Vec` per line: links and their footnotes in the
/// link style and linked to their URL (added to `urls`), and `spacing - 1`
/// blank lines after each line.
fn body_chars(text: &str, t: &Theme, spacing: u16, urls: &mut Vec<String>) -> Vec<Vec<StyledChar>> {
    let mut notes = HashMap::new();
    for line in text.lines() {
        if let Some(c) = LINK_NOTE.captures(line) {
            notes.insert(c[1].to_string(), add_url(urls, &c[2]));
        }
    }
    // Byte ranges of link references and the URL each points to.
    let refs: Vec<(Range<usize>, Option<usize>)> = LINK_REF
        .captures_iter(text)
        .map(|c| {
            let link = notes.get(&c[1]).copied().flatten();
            (c.get(0).expect("whole match").range(), link)
        })
        .collect();
    let mut refs = refs.iter().peekable();
    let mut out = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let note = LINK_NOTE
            .captures(line)
            .map(|c| notes.get(&c[1]).copied().flatten());
        let line_start = offset;
        offset += line.len() + 1;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(link) = note {
            out.push(styled_chars(line, t.link, link));
        } else {
            let mut chars = styled_chars(line, t.text, None);
            for (ch, (i, _)) in chars.iter_mut().zip(line.char_indices()) {
                let at = line_start + i;
                while refs.next_if(|(r, _)| r.end <= at).is_some() {}
                if let Some((r, link)) = refs.peek()
                    && r.contains(&at)
                {
                    ch.style = t.link;
                    ch.link = *link;
                }
            }
            out.push(chars);
        }
        for _ in 1..spacing {
            out.push(Vec::new());
        }
    }
    // `lines()` doesn't give a last empty line after a final newline.
    if text.ends_with('\n') {
        out.truncate(out.len() - usize::from(spacing.max(1)));
    }
    out
}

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
        (
            &[MergeTag],
            "mark tag to merge, then open the target (Tags tab)",
        ),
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

    /// Runs of `line` with the same style and link, as text.
    fn runs(line: &[StyledChar]) -> Vec<(String, Style, Option<usize>)> {
        line.chunk_by(|a, b| (a.style, a.link) == (b.style, b.link))
            .map(|r| (r.iter().map(|c| c.c).collect(), r[0].style, r[0].link))
            .collect()
    }

    #[test]
    fn links_and_footnotes_use_the_link_style() {
        let t = Theme::default();
        let mut urls = Vec::new();
        let text = "Read [the docs][1] now, [not\nweb][2].\n\n\
                    [1]: https://example.com/docs\n[2]: javascript:alert(1)\n";
        let lines = body_chars(text, &t, 1, &mut urls);
        assert_eq!(urls, vec!["https://example.com/docs"]);
        assert_eq!(
            runs(&lines[0]),
            vec![
                ("Read ".into(), t.text, None),
                ("[the docs][1]".into(), t.link, Some(0)),
                (" now, ".into(), t.text, None),
                ("[not".into(), t.link, None),
            ]
        );
        assert_eq!(
            runs(&lines[1])[0],
            ("web][2]".into(), t.link, None),
            "a reference wrapped onto the next line"
        );
        assert!(lines[2].is_empty());
        assert_eq!(
            runs(&lines[3]),
            vec![("[1]: https://example.com/docs".into(), t.link, Some(0))]
        );
        assert_eq!(lines.len(), 5, "no extra line for the final newline");
        // Brackets that aren't links are left alone.
        let plain = body_chars("a [b] c", &t, 1, &mut urls);
        assert_eq!(runs(&plain[0]), vec![("a [b] c".into(), t.text, None)]);
    }

    #[test]
    fn wrap_breaks_after_spaces_and_inside_long_words() {
        let rows = |s: &str, w| -> Vec<String> {
            let line = styled_chars(s, Style::default(), None);
            wrap(&line, w)
                .iter()
                .map(|r| r.iter().map(|c| c.c).collect())
                .collect()
        };
        assert_eq!(rows("one two three", 7), vec!["one two", "three"]);
        assert_eq!(rows("one two three", 8), vec!["one two ", "three"]);
        assert_eq!(rows("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(rows("[1]: abcdefgh", 6), vec!["[1]: a", "bcdefg", "h"]);
        assert_eq!(rows("ab cdefgh", 4), vec!["ab c", "defg", "h"]);
        assert_eq!(rows("", 4), vec![""]);
        assert_eq!(rows("日本語", 4), vec!["日本", "語"], "by display width");
    }

    #[test]
    fn long_footnote_urls_are_whole_and_clickable() {
        let mut config = Config::default();
        config.ui.reader_width = 30;
        let mut app = reader_app(config);
        let url = "https://example.com/a/very/long/path/that/goes/past/the/reader/width";
        let html = format!("<p>See <a href=\"{url}\">this</a>.</p>");
        app.reader.as_mut().unwrap().text = app.render_entry(&Entry {
            content: html,
            ..app.reader.as_ref().unwrap().entry.clone()
        });
        let s = screen_sized(&mut app, 30);
        let shown: String = s
            .lines()
            .map(|l| l.trim_matches(|c| c == ' ' || c == '│'))
            .collect();
        assert!(shown.contains(url), "{s}");
        let links: Vec<_> = app.hyperlinks.iter().filter(|l| l.url == url).collect();
        let total: u16 = links.iter().map(|l| l.width).sum();
        // "[this][1]" and "[1]: " plus the URL.
        assert_eq!(
            usize::from(total),
            "[this][1]".len() + "[1]: ".len() + url.len()
        );
        assert!(links.len() >= 4, "the URL takes several rows: {links:?}");
        assert!(links.iter().all(|l| l.width <= 30));

        // Popups cover the links.
        app.perform(Action::Help).unwrap();
        screen_sized(&mut app, 30);
        assert!(app.hyperlinks.is_empty());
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
