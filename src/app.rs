//! Application state and key handling, independent of the terminal so it can
//! be unit tested.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::config::Config;
use crate::db::Db;
use crate::feed::is_web_url;
pub use crate::keys::Action;
use crate::keys::Keymap;
use crate::model::{
    Entry, Feed, FeedSummary, Stats, Suggestion, TagInfo, TagSource, TagState, TagSummary,
    parse_tags, tag_key,
};
use crate::plugin::Registry;
use crate::refresh::{self, FetchResult, PageJob};
use crate::tagging::Tagger;
use crate::theme::Theme;

#[derive(Debug, Clone, PartialEq)]
pub enum View {
    /// Inbox: every entry not yet archived, across all feeds.
    Dashboard,
    /// List of subscribed feeds.
    Feeds,
    /// Starred entries from all feeds.
    Starred,
    /// Every tag: on feeds, on entries, and muted ones.
    Tags,
    /// Entries of one feed.
    Entries { feed_id: i64 },
    /// Entries of every feed with a tag.
    Tag { name: String },
    /// A single entry.
    Reader { entry_id: i64 },
    /// Entries from all feeds matching a search.
    Search { query: String },
}

/// Which list a view shows (the reader steps through the list below it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListKind {
    Entries,
    Feeds,
    Tags,
    Reader,
}

impl View {
    fn list_kind(&self) -> ListKind {
        match self {
            View::Dashboard
            | View::Starred
            | View::Entries { .. }
            | View::Tag { .. }
            | View::Search { .. } => ListKind::Entries,
            View::Feeds => ListKind::Feeds,
            View::Tags => ListKind::Tags,
            View::Reader { .. } => ListKind::Reader,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum Field {
    Url,
    Title,
    Tags,
}

impl Field {
    fn next(self) -> Self {
        match self {
            Field::Url => Field::Title,
            Field::Title => Field::Tags,
            Field::Tags => Field::Url,
        }
    }

    fn prev(self) -> Self {
        self.next().next()
    }
}

/// A row in the feed list: a tag header, or a feed listed under a tag (or
/// under none).
#[derive(Debug, Clone, PartialEq)]
pub enum FeedRow {
    Tag {
        name: String,
        unread: i64,
        total: i64,
        collapsed: bool,
    },
    /// A feed, and the tag group it is listed under.
    Feed(FeedSummary, Option<String>),
}

/// Identifies a list row across reloads, so the cursor can follow it.
#[derive(Debug, Clone, PartialEq)]
enum Key {
    /// An entry.
    Id(i64),
    /// A feed in the feed list, under a tag group (a feed can be in several).
    Feed(i64, Option<String>),
    Tag(String),
}

impl Key {
    /// The same row (tag names ignore case).
    fn same(&self, other: &Key) -> bool {
        match (self, other) {
            (Key::Tag(a), Key::Tag(b)) => a.eq_ignore_ascii_case(b),
            _ => self == other,
        }
    }
}

/// A row of one of the lists (`App::entries`, `rows` or `tags`).
trait Row {
    fn key(&self) -> Key;
    /// Has unread entries (for "next unread").
    fn unread(&self) -> bool;
}

impl Row for Entry {
    fn key(&self) -> Key {
        Key::Id(self.id)
    }
    fn unread(&self) -> bool {
        !self.read
    }
}

impl Row for FeedRow {
    fn key(&self) -> Key {
        match self {
            FeedRow::Tag { name, .. } => Key::Tag(name.clone()),
            FeedRow::Feed(s, tag) => Key::Feed(s.feed.id, tag.clone()),
        }
    }
    fn unread(&self) -> bool {
        match self {
            FeedRow::Tag { unread, .. } => *unread > 0,
            FeedRow::Feed(s, _) => s.unread > 0,
        }
    }
}

impl Row for TagInfo {
    fn key(&self) -> Key {
        Key::Tag(self.summary.name.clone())
    }
    fn unread(&self) -> bool {
        self.summary.unread > 0
    }
}

/// The feed list: untagged feeds first, then each tag (alphabetically) as a
/// header row with its feeds under it. A feed with several tags is listed
/// under each; tags used only on entries are left to the Tags tab. Tag counts
/// come from `tags` (entries of its feeds plus entries tagged directly).
/// Collapsed tags hide their feeds unless `filtering` (then `feeds` holds
/// only the matching feeds, and tags without one are dropped).
fn feed_rows(feeds: &[FeedSummary], tags: &[TagSummary], filtering: Option<&str>) -> Vec<FeedRow> {
    let mut rows: Vec<FeedRow> = feeds
        .iter()
        .filter(|s| s.feed.tags.is_empty())
        .map(|s| FeedRow::Feed(s.clone(), None))
        .collect();
    for tag in tags {
        let members: Vec<&FeedSummary> = feeds
            .iter()
            .filter(|s| has_tag(&s.feed, &tag.name))
            .collect();
        if members.is_empty() {
            continue;
        }
        let collapsed = tag.collapsed && filtering.is_none();
        rows.push(FeedRow::Tag {
            name: tag.name.clone(),
            unread: tag.unread,
            total: tag.total,
            collapsed,
        });
        if !collapsed {
            rows.extend(
                members
                    .into_iter()
                    .map(|s| FeedRow::Feed(s.clone(), Some(tag.name.clone()))),
            );
        }
    }
    rows
}

/// How the Tags tab is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TagSort {
    #[default]
    Name,
    /// Most entries first.
    Count,
    /// Newest entry first.
    Recent,
}

impl TagSort {
    fn next(self) -> Self {
        match self {
            TagSort::Name => TagSort::Count,
            TagSort::Count => TagSort::Recent,
            TagSort::Recent => TagSort::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TagSort::Name => "name",
            TagSort::Count => "count",
            TagSort::Recent => "recent",
        }
    }

    /// Sort `tags` (which come sorted by name, so ties stay by name).
    fn apply(self, tags: &mut [TagInfo]) {
        match self {
            TagSort::Name => {}
            TagSort::Count => tags.sort_by_key(|t| std::cmp::Reverse(t.summary.total)),
            TagSort::Recent => tags.sort_by(|a, b| b.latest.cmp(&a.latest)),
        }
    }
}

/// One row of the entry tags panel.
#[derive(Debug, Clone, PartialEq)]
pub enum PanelRow {
    /// On the entry (accepted by the user); can be removed.
    Tag(String, TagSource),
    /// Applied automatically; can be kept (accepted) or removed.
    Auto(String, TagSource),
    /// Waiting for a decision.
    Suggested(String, TagSource),
    /// Comes from the entry's feed; edited with the feed.
    Feed(String),
}

impl PanelRow {
    pub fn tag(&self) -> &str {
        match self {
            PanelRow::Tag(t, _)
            | PanelRow::Auto(t, _)
            | PanelRow::Suggested(t, _)
            | PanelRow::Feed(t) => t,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeedForm {
    /// `None` when adding, `Some(id)` when editing.
    pub editing: Option<i64>,
    pub url: String,
    pub title: String,
    /// Comma-separated tags.
    pub tags: String,
    pub focus: Field,
}

/// An action that asks for confirmation first.
#[derive(Debug, Clone, PartialEq)]
pub enum Confirmable {
    DeleteFeed {
        feed_id: i64,
        title: String,
    },
    Archive {
        entry_ids: Vec<i64>,
    },
    MergeTags {
        sources: Vec<String>,
        target: String,
    },
}

/// A link the reader drew, for the event loop to make clickable in the
/// terminal (OSC 8). A link wrapped over several rows has one per row,
/// sharing `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hyperlink {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub id: usize,
    pub url: String,
}

/// What a one-line prompt is for.
#[derive(Debug, Clone, PartialEq)]
pub enum Prompt {
    /// Editing `App::filter`; the list narrows as you type.
    Filter,
    /// A search across all entries.
    Search,
    /// A tag to add to an entry, from the tags panel (`selected` is the
    /// panel's cursor to return to).
    AddEntryTag { entry_id: i64, selected: usize },
    /// Renaming tag `old`; an empty name removes the tag from its feeds and
    /// rejects it on entries.
    RenameTag { old: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    Form(FeedForm),
    /// Waiting for y/n before running `action`.
    Confirm {
        prompt: String,
        action: Confirmable,
    },
    /// The key list, scrolled down `scroll` rows (clamped by the UI).
    Help {
        scroll: u16,
    },
    /// Typing a line of `text` for `kind`.
    Prompt {
        kind: Prompt,
        text: String,
    },
    /// The tags panel for an entry: its tags, suggestions and feed tags.
    EntryTags {
        entry_id: i64,
        selected: usize,
    },
}

/// Apply a line-editing key (typing, Backspace, Ctrl-U) to `s`.
fn edit_line(s: &mut String, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Backspace => {
            s.pop();
        }
        KeyCode::Char('u') if ctrl => s.clear(),
        KeyCode::Char(c) if !ctrl => s.push(c),
        _ => {}
    }
}

fn has_tag(feed: &Feed, tag: &str) -> bool {
    feed.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
}

/// Case-insensitive substring match against any of `fields`.
/// `query` must already be lowercase.
fn matches(query: &str, fields: &[&str]) -> bool {
    fields.iter().any(|f| f.to_lowercase().contains(query))
}

/// What `App::load` read for the current view (see `App::loaded`).
#[derive(Default)]
struct Loaded {
    entries: Vec<Entry>,
    feeds: Vec<FeedSummary>,
    tags: Vec<TagInfo>,
    /// For the feed list's tag rows.
    tag_summaries: Vec<TagSummary>,
}

/// The entry open in the reader, with its rendered body.
pub struct Reader {
    pub entry: Entry,
    pub text: String,
}

pub struct App {
    pub db: Db,
    /// Shared with the fetch workers, which run plugins on article pages.
    pub plugins: Arc<Registry>,
    pub config: Config,
    pub keymap: Keymap,
    pub tagger: Tagger,
    /// Styles built from `config.ui`.
    pub theme: Theme,
    /// Navigation stack; the last element is the current view.
    pub stack: Vec<View>,
    /// For each view below the top, the row its cursor was on, restored when
    /// returning to it (one shorter than `stack`).
    cursors: Vec<Option<Key>>,
    pub mode: Mode,
    pub selected: usize,
    /// Narrows the current list; empty means no filter. Cleared when moving
    /// to a different list, kept while reading.
    pub filter: String,
    pub feeds: Vec<FeedSummary>,
    /// `feeds` grouped by tag, as shown in the feed list.
    pub rows: Vec<FeedRow>,
    /// The Tags tab's rows (filtered and sorted), loaded only on that tab.
    pub tags: Vec<TagInfo>,
    pub tag_sort: TagSort,
    /// Tags marked on the Tags tab to merge into the one picked next, in
    /// the order marked. Cleared when leaving the tab.
    pub merging: Vec<String>,
    /// The current view's data as loaded, before the filter: typing a
    /// filter narrows this without going back to the database.
    loaded: Loaded,
    /// Background results were stored since the view was last loaded (see
    /// `refresh_view`).
    stale: bool,
    pub entries: Vec<Entry>,
    pub stats: Stats,
    pub reader: Option<Reader>,
    /// Reader scroll offset; clamped by the UI.
    pub scroll: u16,
    pub status: Option<String>,
    pub should_quit: bool,
    /// Feeds the runner should fetch. Drained by the event loop.
    pub refresh_queue: Vec<Feed>,
    /// Article pages to fetch for plugins that want them. Drained by the
    /// event loop.
    pub page_queue: Vec<PageJob>,
    /// Feeds the user asked to refresh (rather than auto-refresh). Their
    /// results always show in the status line, even "no changes".
    requested: HashSet<i64>,
    /// Ids of feeds currently being fetched.
    pub in_flight: HashSet<i64>,
    /// Link the runner should open in a browser.
    pub open_request: Option<String>,
    /// Rows visible in the list area (updated by the UI) for paging.
    pub page_size: usize,
    /// The list's first visible row, kept by the UI between frames so the
    /// list only scrolls when the cursor would leave the screen. Reset
    /// when the view changes.
    pub list_offset: Cell<usize>,
    /// Links on screen, recorded by the UI on each draw.
    pub hyperlinks: Vec<Hyperlink>,
}

impl App {
    pub fn new(db: Db, plugins: impl Into<Arc<Registry>>, config: Config) -> Result<Self> {
        let keymap = Keymap::new(&config.keys).context("invalid [keys] in config")?;
        let tagger = Tagger::new(&config.tags)?;
        // Tags stored under an alias (or spelled differently from another)
        // become the tag they are.
        db.merge_tags(tagger.alias_pairs())?;
        let theme = Theme::new(&config.ui)?;
        let mut app = Self {
            db,
            plugins: plugins.into(),
            tagger,
            theme,
            config,
            keymap,
            stack: vec![View::Dashboard],
            cursors: Vec::new(),
            mode: Mode::Normal,
            selected: 0,
            filter: String::new(),
            feeds: Vec::new(),
            rows: Vec::new(),
            tags: Vec::new(),
            tag_sort: TagSort::default(),
            merging: Vec::new(),
            loaded: Loaded::default(),
            stale: false,
            entries: Vec::new(),
            stats: Stats::default(),
            reader: None,
            scroll: 0,
            status: None,
            should_quit: false,
            refresh_queue: Vec::new(),
            requested: HashSet::new(),
            page_queue: Vec::new(),
            in_flight: HashSet::new(),
            open_request: None,
            page_size: 10,
            list_offset: Cell::new(0),
            hyperlinks: Vec::new(),
        };
        app.load(None)?;
        Ok(app)
    }

    pub fn view(&self) -> &View {
        self.stack.last().expect("view stack is never empty")
    }

    /// The first key bound to `action`, for messages and hints.
    pub fn key_hint(&self, action: Action) -> String {
        self.keymap
            .hint(action)
            .unwrap_or_else(|| format!("<{} unbound>", action.name()))
    }

    /// Row `i` of the current list (for the reader, the list it was opened
    /// from).
    fn row(&self, i: usize) -> Option<&dyn Row> {
        match self.view().list_kind() {
            ListKind::Entries | ListKind::Reader => self.entries.get(i).map(|r| r as &dyn Row),
            ListKind::Feeds => self.rows.get(i).map(|r| r as &dyn Row),
            ListKind::Tags => self.tags.get(i).map(|r| r as &dyn Row),
        }
    }

    fn list_len(&self) -> usize {
        match self.view().list_kind() {
            ListKind::Entries | ListKind::Reader => self.entries.len(),
            ListKind::Feeds => self.rows.len(),
            ListKind::Tags => self.tags.len(),
        }
    }

    /// Key of the selected row.
    fn selected_key(&self) -> Option<Key> {
        if self.view().list_kind() == ListKind::Reader {
            return None;
        }
        self.row(self.selected).map(Row::key)
    }

    /// Where the row `key` is in the current list. A feed is looked for
    /// under the same tag first, then anywhere.
    fn position(&self, key: &Key) -> Option<usize> {
        let find = |same: &dyn Fn(&Key) -> bool| {
            (0..self.list_len()).position(|i| self.row(i).is_some_and(|r| same(&r.key())))
        };
        find(&|k| k.same(key)).or_else(|| match key {
            Key::Feed(id, _) => find(&|k| matches!(k, Key::Feed(other, _) if other == id)),
            _ => None,
        })
    }

    /// Reload the current view from the database, keeping the cursor on the
    /// same row even if rows were added or removed around it.
    pub fn reload(&mut self) -> Result<()> {
        let keep = self.selected_key();
        self.load(keep)
    }

    /// Load the current view from the database and put the cursor on the row
    /// `select` if it is present.
    fn load(&mut self, select: Option<Key>) -> Result<()> {
        self.stats = self.db.stats()?;
        self.loaded.feeds = self.db.feed_summaries()?;
        // Only what this view shows.
        self.loaded.tag_summaries.clear();
        match self.view().clone() {
            View::Dashboard => self.loaded.entries = self.db.inbox_entries()?,
            View::Starred => self.loaded.entries = self.db.starred_entries()?,
            View::Feeds => self.loaded.tag_summaries = self.db.tag_summaries()?,
            View::Tags => {
                self.loaded.tags = self.db.tag_list()?;
                self.tag_sort.apply(&mut self.loaded.tags);
            }
            View::Entries { feed_id } => {
                self.loaded.entries = self.db.entries_for_feed(feed_id)?;
            }
            View::Tag { name } => self.loaded.entries = self.db.entries_for_tag(&name)?,
            View::Search { query } => self.loaded.entries = self.db.search_entries(&query)?,
            View::Reader { entry_id } => {
                self.reader = self.db.entry(entry_id)?.map(|entry| Reader {
                    text: self.render_entry(&entry),
                    entry,
                });
            }
        }
        self.present(select)
    }

    /// Build the current view's rows from what was loaded, narrowed by the
    /// filter, and put the cursor on the row `select` if it is present.
    fn present(&mut self, select: Option<Key>) -> Result<()> {
        let q = self.filter.to_lowercase();
        let filtering = !q.is_empty();
        self.feeds = self.loaded.feeds.clone();
        match self.view().list_kind() {
            ListKind::Feeds => {
                if filtering {
                    self.feeds.retain(|s| {
                        matches(&q, &[&s.feed.title, &s.feed.url])
                            || s.feed.tags.iter().any(|t| t.to_lowercase().contains(&q))
                    });
                }
                // While filtering, show every match even inside collapsed tags.
                self.rows = feed_rows(
                    &self.feeds,
                    &self.loaded.tag_summaries,
                    filtering.then_some(q.as_str()),
                );
            }
            ListKind::Tags => {
                self.tags = self.loaded.tags.clone();
                if filtering {
                    self.tags
                        .retain(|t| t.summary.name.to_lowercase().contains(&q));
                }
            }
            // The reader keeps the (already filtered) list it came from.
            ListKind::Reader => {}
            ListKind::Entries => {
                self.entries = self.loaded.entries.clone();
                if filtering {
                    self.entries.retain(|e| {
                        let author = e.author.as_deref().unwrap_or_default();
                        matches(&q, &[&e.title, &e.feed_title, author])
                            || e.tags.iter().any(|t| t.to_lowercase().contains(&q))
                    });
                }
            }
        }
        let found = select.and_then(|key| self.position(&key));
        if let Some(i) = found {
            self.selected = i;
        }
        self.selected = self.selected.min(self.list_len().saturating_sub(1));
        Ok(())
    }

    pub(crate) fn render_entry(&self, entry: &Entry) -> String {
        let width = usize::from(self.config.ui.reader_width.max(20));
        // Footnote URLs stay whole, so they read (and copy) as one link;
        // the reader wraps them.
        let mut body = html2text::config::plain()
            .no_link_wrapping()
            .string_from_read(entry.content.as_bytes(), width)
            .unwrap_or_else(|_| entry.content.clone());
        self.plugins.render_entry(entry, &mut body);
        body
    }

    /// The entry under the cursor, or the one open in the reader.
    pub fn current_entry(&self) -> Option<&Entry> {
        match self.view().list_kind() {
            ListKind::Reader => self.reader.as_ref().map(|r| &r.entry),
            ListKind::Entries => self.entries.get(self.selected),
            ListKind::Feeds | ListKind::Tags => None,
        }
    }

    /// The feed the user is on: the selected feed in the feed list, or the
    /// feed whose entries are listed (also while reading one of them).
    /// Lists mixing feeds (inbox, starred, a tag, search) have none.
    fn current_feed(&self) -> Option<Feed> {
        let list = match self.view() {
            View::Reader { .. } => self.stack.iter().rev().nth(1)?,
            view => view,
        };
        let id = match list {
            View::Feeds => match self.selected_key()? {
                Key::Feed(id, _) => id,
                _ => return None,
            },
            View::Entries { feed_id } => *feed_id,
            _ => return None,
        };
        self.db.feed(id).ok().flatten()
    }

    /// The tag row under the cursor: a tag header in the feed list, or a
    /// row of the Tags tab.
    fn selected_tag(&self) -> Option<String> {
        match self.selected_key()? {
            Key::Tag(name) => Some(name),
            _ => None,
        }
    }

    /// The tag the user is on: a tag row, or the open tag view.
    fn current_tag(&self) -> Option<String> {
        match self.view() {
            View::Tag { name } => Some(name.clone()),
            _ => self.selected_tag(),
        }
    }

    fn push(&mut self, view: View) -> Result<()> {
        let cursor = self.selected_key();
        self.push_with_cursor(view, cursor)
    }

    /// Push `view`, remembering `cursor` as the row to return to below it.
    fn push_with_cursor(&mut self, view: View, cursor: Option<Key>) -> Result<()> {
        if !matches!(view, View::Reader { .. }) {
            self.filter.clear();
        }
        self.merging.clear();
        self.cursors.push(cursor);
        self.stack.push(view);
        self.scroll = 0;
        self.list_offset.set(0);
        self.load(None)
    }

    /// Remove the top view without loading the one below; returns the
    /// cursor saved for the view below.
    fn pop_view(&mut self) -> Option<Key> {
        let left = self.stack.pop();
        self.list_offset.set(0);
        // Filters belong to a list; reading keeps the list's filter.
        if !matches!(left, Some(View::Reader { .. })) {
            self.filter.clear();
        }
        self.cursors.pop().flatten()
    }

    fn pop(&mut self) -> Result<()> {
        if self.stack.len() > 1 {
            let cursor = self.pop_view();
            self.reader = None;
            self.load(cursor)?;
        }
        Ok(())
    }

    fn switch_root(&mut self, view: View) -> Result<()> {
        self.merging.clear();
        self.stack = vec![view];
        self.cursors.clear();
        self.list_offset.set(0);
        self.selected = 0;
        self.filter.clear();
        self.reader = None;
        self.load(None)
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.status = None;
        if let Err(e) = self.dispatch_key(key) {
            self.status = Some(format!("error: {e:#}"));
        }
    }

    fn dispatch_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return Ok(());
        }
        // Modal states consume the key; handlers put the mode back if it
        // should stay open.
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => {
                if let Some(action) = self.keymap.action(key) {
                    self.perform(action)?;
                }
            }
            Mode::Help { scroll } => self.help_key(key, scroll),
            Mode::EntryTags { entry_id, selected } => {
                self.tags_panel_key(key, entry_id, selected)?
            }
            Mode::Confirm { action, .. } => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.confirmed(action)?;
                }
            }
            Mode::Form(form) => self.form_key(key, form)?,
            Mode::Prompt { kind, mut text } => match key.code {
                KeyCode::Esc => self.prompt_cancelled(kind)?,
                KeyCode::Enter => self.prompt_done(kind, text)?,
                _ => {
                    edit_line(&mut text, key);
                    if kind == Prompt::Filter {
                        // Narrow what's loaded; no need to go back to the
                        // database.
                        self.filter.clone_from(&text);
                        let keep = self.selected_key();
                        self.present(keep)?;
                    }
                    self.mode = Mode::Prompt { kind, text };
                }
            },
        }
        Ok(())
    }

    fn start_prompt(&mut self, kind: Prompt, text: String) {
        self.mode = Mode::Prompt { kind, text };
    }

    fn prompt_cancelled(&mut self, kind: Prompt) -> Result<()> {
        match kind {
            Prompt::Filter => {
                self.filter.clear();
                let keep = self.selected_key();
                self.present(keep)?;
            }
            Prompt::AddEntryTag { entry_id, selected } => {
                self.mode = Mode::EntryTags { entry_id, selected };
            }
            Prompt::Search | Prompt::RenameTag { .. } => {}
        }
        Ok(())
    }

    fn prompt_done(&mut self, kind: Prompt, text: String) -> Result<()> {
        match kind {
            // Already applied while typing.
            Prompt::Filter => {}
            Prompt::Search => {
                let query = text.trim().to_string();
                if !query.is_empty() {
                    // A new search replaces the current results, and still
                    // returns to where the first search started.
                    let cursor = if matches!(self.view(), View::Search { .. }) {
                        self.pop_view()
                    } else {
                        self.selected_key()
                    };
                    self.selected = 0;
                    self.push_with_cursor(View::Search { query }, cursor)?;
                }
            }
            Prompt::AddEntryTag {
                entry_id,
                mut selected,
            } => {
                if let Some(name) = self.tagger.canonical(&text) {
                    self.add_entry_tag(entry_id, &name)?;
                    self.reload()?;
                    // On the tag just added.
                    let rows = self.panel_rows(entry_id)?;
                    if let Some(i) = rows
                        .iter()
                        .position(|r| r.tag().eq_ignore_ascii_case(&name))
                    {
                        selected = i;
                    }
                }
                self.mode = Mode::EntryTags { entry_id, selected };
            }
            Prompt::RenameTag { old } => {
                // An alias renames to the tag it stands for.
                let name = self.tagger.canonical(&text).unwrap_or_default();
                self.db.rename_tag(&old, Some(&name))?;
                self.status = Some(if name.is_empty() {
                    format!("removed tag {old} from its feeds and entries")
                } else {
                    format!("renamed {old} to {name}")
                });
                self.load((!name.is_empty()).then_some(Key::Tag(name)))?;
            }
        }
        Ok(())
    }

    /// Keys in the help popup: the movement keys scroll it, anything else
    /// closes it.
    fn help_key(&mut self, key: KeyEvent, scroll: u16) {
        let page = u16::try_from(self.page_size.max(1)).unwrap_or(u16::MAX);
        let scroll = match self.keymap.action(key) {
            Some(Action::Down) => scroll.saturating_add(1),
            Some(Action::Up) => scroll.saturating_sub(1),
            Some(Action::PageDown) => scroll.saturating_add(page),
            Some(Action::PageUp) => scroll.saturating_sub(page),
            Some(Action::Top) => 0,
            Some(Action::Bottom) => u16::MAX,
            _ => return,
        };
        self.mode = Mode::Help { scroll };
    }

    /// Tag an entry with `name` (the user's own), and with what it implies
    /// (applied automatically).
    fn add_entry_tag(&mut self, entry_id: i64, name: &str) -> Result<()> {
        self.db
            .set_entry_tag(entry_id, name, TagState::Accepted, TagSource::User)?;
        let implied: Vec<Suggestion> = self
            .tagger
            .implied(name)
            .into_iter()
            .map(|tag| Suggestion {
                tag,
                source: TagSource::Implied,
                accept: false,
            })
            .collect();
        if !implied.is_empty()
            && let Some(entry) = self.db.entry(entry_id)?
        {
            self.db
                .suggest_entry_tags(entry_id, entry.feed_id, &implied)?;
        }
        Ok(())
    }

    /// Rows of the tags panel for `entry_id`: its tags and suggestions
    /// together by name (so accepting one doesn't move it), then its feed's
    /// tags.
    pub fn panel_rows(&self, entry_id: i64) -> Result<Vec<PanelRow>> {
        let mut rows = Vec::new();
        for t in self.db.entry_tags(entry_id)? {
            match t.state {
                TagState::Accepted => rows.push(PanelRow::Tag(t.tag, t.source)),
                TagState::Auto => rows.push(PanelRow::Auto(t.tag, t.source)),
                TagState::Suggested => rows.push(PanelRow::Suggested(t.tag, t.source)),
                TagState::Rejected => {}
            }
        }
        if let Some(entry) = self.db.entry(entry_id)?
            && let Some(feed) = self.db.feed(entry.feed_id)?
        {
            rows.extend(feed.tags.into_iter().map(PanelRow::Feed));
        }
        Ok(rows)
    }

    /// Keys in the tags panel: move with j/k, arrows or the configured
    /// up/down keys, y/Enter accept (or keep an automatic tag), n/d reject
    /// or remove, A accept and keep all, a add, Esc / q / t (or the
    /// configured back, quit and tags keys) close.
    fn tags_panel_key(&mut self, key: KeyEvent, entry_id: i64, selected: usize) -> Result<()> {
        let rows = self.panel_rows(entry_id)?;
        let last = rows.len().saturating_sub(1);
        let mut selected = selected.min(last);
        let row = rows.get(selected);
        let set = |app: &mut Self, tag: &str, state| -> Result<()> {
            app.db
                .set_entry_tag(entry_id, tag, state, TagSource::User)?;
            app.reload()
        };
        let action = self.keymap.action(key);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 't') => return Ok(()),
            _ if matches!(action, Some(Action::Back | Action::Quit | Action::EditTags)) => {
                return Ok(());
            }
            KeyCode::Char('j') | KeyCode::Down => selected = (selected + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => selected = selected.saturating_sub(1),
            _ if action == Some(Action::Down) => selected = (selected + 1).min(last),
            _ if action == Some(Action::Up) => selected = selected.saturating_sub(1),
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some(PanelRow::Suggested(tag, _) | PanelRow::Auto(tag, _)) = row {
                    set(self, &tag.clone(), TagState::Accepted)?;
                }
            }
            KeyCode::Char('n' | 'd' | 'x') | KeyCode::Delete | KeyCode::Backspace => match row {
                Some(
                    PanelRow::Suggested(tag, _) | PanelRow::Auto(tag, _) | PanelRow::Tag(tag, _),
                ) => {
                    set(self, &tag.clone(), TagState::Rejected)?;
                    // The row is gone: stay on the one that took its place.
                    let left = self.panel_rows(entry_id)?.len();
                    selected = selected.min(left.saturating_sub(1));
                }
                Some(PanelRow::Feed(_)) => {
                    let edit = self.key_hint(Action::Edit);
                    self.status = Some(format!(
                        "feed tags are edited with the feed ({edit} in Feeds)"
                    ));
                }
                None => {}
            },
            KeyCode::Char('A') => {
                for row in &rows {
                    if let PanelRow::Suggested(tag, _) | PanelRow::Auto(tag, _) = row {
                        self.db.set_entry_tag(
                            entry_id,
                            tag,
                            TagState::Accepted,
                            TagSource::User,
                        )?;
                    }
                }
                self.reload()?;
            }
            KeyCode::Char('a') => {
                self.start_prompt(Prompt::AddEntryTag { entry_id, selected }, String::new());
                return Ok(());
            }
            _ => {}
        }
        self.mode = Mode::EntryTags { entry_id, selected };
        Ok(())
    }

    fn confirmed(&mut self, action: Confirmable) -> Result<()> {
        match action {
            Confirmable::DeleteFeed { feed_id, title } => {
                // Drop any views referencing the deleted feed, back to the
                // root list on the row the user came from, so the cursor
                // stays where the feed was (on its neighbour).
                if self.stack.len() > 1 {
                    let cursor = self.cursors.first().cloned().flatten();
                    self.stack.truncate(1);
                    self.cursors.clear();
                    self.filter.clear();
                    self.reader = None;
                    self.list_offset.set(0);
                    self.load(cursor)?;
                }
                self.db.delete_feed(feed_id)?;
                self.load(None)?;
                self.status = Some(format!("deleted {title}"));
            }
            Confirmable::Archive { entry_ids } => {
                self.db.set_archived(&entry_ids, true)?;
                self.status = Some(format!("archived {} entries", entry_ids.len()));
                self.reload()?;
            }
            Confirmable::MergeTags { sources, target } => {
                self.db.merge_tags_into(&sources, &target)?;
                self.merging.clear();
                self.status = Some(format!("merged {} into {target}", sources.join(", ")));
                self.load(Some(Key::Tag(target)))?;
            }
        }
        Ok(())
    }

    fn form_key(&mut self, key: KeyEvent, mut form: FeedForm) -> Result<()> {
        let field = match form.focus {
            Field::Url => &mut form.url,
            Field::Title => &mut form.title,
            Field::Tags => &mut form.tags,
        };
        match key.code {
            KeyCode::Esc => return Ok(()),
            KeyCode::Enter => {
                // Keep the form open on error (e.g. duplicate URL).
                let result = self.submit_form(&form);
                if result.is_err() {
                    self.mode = Mode::Form(form);
                }
                return result;
            }
            KeyCode::Tab | KeyCode::Down => form.focus = form.focus.next(),
            KeyCode::BackTab | KeyCode::Up => form.focus = form.focus.prev(),
            _ => edit_line(field, key),
        }
        self.mode = Mode::Form(form);
        Ok(())
    }

    fn submit_form(&mut self, form: &FeedForm) -> Result<()> {
        // Aliases become the tag they stand for (once, if both are typed).
        let mut seen = HashSet::new();
        let tags: Vec<String> = parse_tags(&form.tags)
            .iter()
            .filter_map(|t| self.tagger.canonical(t))
            .filter(|t| seen.insert(tag_key(t)))
            .collect();
        match form.editing {
            Some(id) => {
                self.db.update_feed(id, &form.url, &form.title)?;
                self.db.set_feed_tags(id, &tags)?;
                self.status = Some("feed updated".into());
            }
            None => {
                let feed = self.db.add_feed(&form.url, &form.title)?;
                self.db.set_feed_tags(feed.id, &tags)?;
                self.status = Some(format!("added {}", feed.title));
                self.refresh_now([feed]);
            }
        }
        self.reload()
    }

    pub fn perform(&mut self, action: Action) -> Result<()> {
        if self.navigate(action)? {
            return Ok(());
        }
        let in_reader = self.view().list_kind() == ListKind::Reader;
        match action {
            Action::Quit => {
                if self.stack.len() > 1 {
                    self.pop()?;
                } else {
                    self.should_quit = true;
                }
            }
            Action::Back if !self.merging.is_empty() => {
                self.merging.clear();
                self.status = Some("merge cancelled".into());
            }
            Action::Open if !self.merging.is_empty() => self.merge_into_selected(),
            Action::MergeTag => self.mark_for_merge(),
            Action::Back if !in_reader && !self.filter.is_empty() => {
                self.filter.clear();
                self.reload()?;
            }
            Action::Back => self.pop()?,
            Action::Open => self.open()?,
            Action::NextTab => match self.stack[0] {
                View::Dashboard => self.switch_root(View::Feeds)?,
                View::Feeds => self.switch_root(View::Starred)?,
                View::Starred => self.switch_root(View::Tags)?,
                _ => self.switch_root(View::Dashboard)?,
            },
            Action::GoDashboard => self.switch_root(View::Dashboard)?,
            Action::GoFeeds => self.switch_root(View::Feeds)?,
            Action::GoStarred => self.switch_root(View::Starred)?,
            Action::GoTags => self.switch_root(View::Tags)?,
            Action::ToggleMute => self.toggle_mute()?,
            Action::CycleSort if self.view() == &View::Tags => {
                self.tag_sort = self.tag_sort.next();
                self.status = Some(format!("tags sorted by {}", self.tag_sort.label()));
                self.reload()?;
            }
            Action::CycleSort => {}
            Action::Add => {
                self.mode = Mode::Form(FeedForm {
                    editing: None,
                    url: String::new(),
                    title: String::new(),
                    // Adding while on a tag gives the new feed that tag.
                    tags: self.current_tag().unwrap_or_default(),
                    focus: Field::Url,
                })
            }
            Action::Edit => self.edit(),
            Action::Delete => self.delete(),
            Action::Refresh => self.refresh()?,
            Action::RefreshAll => {
                let all = self.live_feeds()?;
                self.refresh_now(all);
            }
            Action::ToggleRead => {
                if let Some(&Entry { id, read, .. }) = self.current_entry() {
                    self.mark_read(id, !read)?;
                    self.reload()?;
                    if !in_reader {
                        self.perform(Action::Down)?;
                    }
                }
            }
            Action::ToggleArchive => self.toggle_archive()?,
            Action::ArchiveAll => self.archive_all(),
            Action::ToggleStar => {
                if let Some(&Entry { id, starred, .. }) = self.current_entry() {
                    self.db.set_starred(id, !starred)?;
                    self.reload()?;
                }
            }
            Action::ToggleFold => self.toggle_fold()?,
            Action::ToggleFoldAll => self.toggle_fold_all()?,
            Action::MarkAllRead => self.mark_all_read()?,
            Action::OpenLink => match self.current_entry().and_then(|e| e.link.clone()) {
                // Links come from untrusted feeds: only hand web URLs to the
                // system opener, never file:// or anything it could treat as
                // an option or app.
                Some(link) if is_web_url(&link) => self.open_request = Some(link),
                Some(_) => self.status = Some("refusing to open non-web link".into()),
                None => self.status = Some("entry has no link".into()),
            },
            // Filtering or searching from the reader would lose its place
            // in the list it is stepping through.
            Action::Filter | Action::Search if in_reader => {}
            Action::Filter => self.start_prompt(Prompt::Filter, self.filter.clone()),
            Action::Search => self.start_prompt(Prompt::Search, String::new()),
            Action::Help => self.mode = Mode::Help { scroll: 0 },
            Action::EditTags => match self.current_entry() {
                Some(e) => {
                    self.mode = Mode::EntryTags {
                        entry_id: e.id,
                        selected: 0,
                    }
                }
                None => self.status = Some("select an entry to see its tags".into()),
            },
            // Handled by `navigate`.
            Action::Up
            | Action::Down
            | Action::PageUp
            | Action::PageDown
            | Action::Top
            | Action::Bottom
            | Action::NextEntry
            | Action::PrevEntry
            | Action::NextUnread => {}
        }
        Ok(())
    }

    /// Moving: scrolling and stepping through entries in the reader, the
    /// cursor in lists. Returns whether `action` was a move.
    fn navigate(&mut self, action: Action) -> Result<bool> {
        let len = self.list_len();
        let last = len.saturating_sub(1);
        let page = self.page_size.max(1);
        if self.view().list_kind() == ListKind::Reader {
            let page = u16::try_from(page).unwrap_or(u16::MAX);
            match action {
                Action::Up => self.scroll = self.scroll.saturating_sub(1),
                Action::Down => self.scroll = self.scroll.saturating_add(1),
                Action::PageUp => self.scroll = self.scroll.saturating_sub(page),
                Action::PageDown => self.scroll = self.scroll.saturating_add(page),
                Action::Top => self.scroll = 0,
                Action::Bottom => self.scroll = u16::MAX,
                Action::NextEntry => self.step_reader(true)?,
                Action::PrevEntry => self.step_reader(false)?,
                Action::NextUnread => {
                    let next = self.next_unread();
                    self.read_at(next, "no more unread")?;
                }
                _ => return Ok(false),
            }
            return Ok(true);
        }
        match action {
            Action::Up | Action::PrevEntry => self.selected = self.selected.saturating_sub(1),
            Action::Down | Action::NextEntry => self.selected = (self.selected + 1).min(last),
            Action::Top => self.selected = 0,
            Action::Bottom => self.selected = last,
            Action::PageUp => self.selected = self.selected.saturating_sub(page),
            Action::PageDown => self.selected = (self.selected + page).min(last),
            Action::NextUnread => match self.next_unread() {
                Some(i) => self.selected = i,
                None => self.status = Some("no more unread".into()),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Tags tab: mute or unmute the selected tag.
    fn toggle_mute(&mut self) -> Result<()> {
        if self.view() != &View::Tags {
            return Ok(());
        }
        let Some(t) = self.tags.get(self.selected) else {
            return Ok(());
        };
        let (name, muted) = (t.summary.name.clone(), !t.muted);
        let n = self.db.set_tag_muted(&name, muted)?;
        self.status = Some(match (muted, n) {
            (false, _) => format!("unmuted {name}"),
            (true, 0) => format!("muted {name}: it will only be suggested"),
            (true, n) => format!(
                "muted {name}: it will only be suggested \
                 ({n} automatic tags are suggestions again)"
            ),
        });
        self.reload()
    }

    /// Mark or unmark the tag under the cursor (Tags tab only) for merging.
    fn mark_for_merge(&mut self) {
        if self.view() != &View::Tags {
            return;
        }
        let Some(name) = self.selected_tag() else {
            return;
        };
        match self.merging.iter().position(|t| *t == name) {
            Some(i) => {
                self.merging.remove(i);
            }
            None => self.merging.push(name),
        }
    }

    /// Ask to merge the marked tags into the one under the cursor.
    fn merge_into_selected(&mut self) {
        let Some(target) = self.selected_tag() else {
            return;
        };
        let sources: Vec<String> = self
            .merging
            .iter()
            .filter(|t| **t != target)
            .cloned()
            .collect();
        if sources.is_empty() {
            self.status = Some(format!("move to the tag to merge {target} into"));
            return;
        }
        let names = match sources.len() {
            1..=3 => sources.join(", "),
            n => format!("{} and {} more", sources[..2].join(", "), n - 2),
        };
        self.mode = Mode::Confirm {
            prompt: format!("Merge {names} into {target}?"),
            action: Confirmable::MergeTags { sources, target },
        };
    }

    /// Rename the tag under the cursor, or edit the current feed.
    fn edit(&mut self) {
        if let Some(name) = self.selected_tag() {
            self.start_prompt(Prompt::RenameTag { old: name.clone() }, name);
        } else if let Some(feed) = self.current_feed() {
            self.mode = Mode::Form(FeedForm {
                editing: Some(feed.id),
                url: feed.url,
                title: feed.title,
                tags: feed.tags.join(", "),
                focus: Field::Url,
            });
        } else if self.view().list_kind() == ListKind::Entries {
            let feeds = self.key_hint(Action::GoFeeds);
            self.status = Some(format!("feeds are edited in the feed list ({feeds})"));
        }
    }

    /// Ask to delete the current feed.
    fn delete(&mut self) {
        if self.selected_tag().is_some() {
            let edit = self.key_hint(Action::Edit);
            self.status = Some(format!("to remove a tag, press {edit} and clear its name"));
        } else if let Some(feed) = self.current_feed() {
            self.mode = Mode::Confirm {
                prompt: format!("Delete \"{}\" and all its entries?", feed.title),
                action: Confirmable::DeleteFeed {
                    feed_id: feed.id,
                    title: feed.title,
                },
            };
        } else if self.view().list_kind() == ListKind::Entries {
            let feeds = self.key_hint(Action::GoFeeds);
            self.status = Some(format!("feeds are deleted from the feed list ({feeds})"));
        }
    }

    /// Refresh the feeds of the current tag, the current feed, or else all.
    fn refresh(&mut self) -> Result<()> {
        if let Some(name) = self.current_tag() {
            let tagged: Vec<Feed> = self
                .live_feeds()?
                .into_iter()
                .filter(|f| has_tag(f, &name))
                .collect();
            if tagged.is_empty() {
                self.status = Some(format!("no feed has the tag {name}"));
            }
            self.refresh_now(tagged);
        } else if let Some(feed) = self.current_feed() {
            // A single feed is retried even if it's gone.
            self.refresh_now([feed]);
        } else {
            let all = self.live_feeds()?;
            self.refresh_now(all);
        }
        Ok(())
    }

    fn toggle_archive(&mut self) -> Result<()> {
        let Some(&Entry { id, archived, .. }) = self.current_entry() else {
            return Ok(());
        };
        self.db.set_archived(&[id], !archived)?;
        self.status = Some(if archived { "un-archived" } else { "archived" }.into());
        if self.view().list_kind() == ListKind::Reader && !archived {
            // Done with this one: back to the list, on the entry after it.
            // (The dashboard drops it, which already leaves the cursor
            // there; other lists keep it.)
            self.pop()?;
            if self.selected_key() == Some(Key::Id(id)) {
                self.perform(Action::Down)?;
            }
            Ok(())
        } else {
            self.reload()
        }
    }

    /// Ask to archive exactly what the list shows, so a filter narrows it.
    fn archive_all(&mut self) {
        if self.view().list_kind() != ListKind::Entries || self.entries.is_empty() {
            return;
        }
        let entry_ids: Vec<i64> = self
            .entries
            .iter()
            .filter(|e| !e.archived)
            .map(|e| e.id)
            .collect();
        if entry_ids.is_empty() {
            self.status = Some("nothing to archive".into());
        } else {
            let unread = self.entries.iter().filter(|e| !e.read).count();
            self.mode = Mode::Confirm {
                prompt: format!(
                    "Archive {} entries ({unread} unread) shown in this list?",
                    entry_ids.len()
                ),
                action: Confirmable::Archive { entry_ids },
            };
        }
    }

    /// Feed list: collapse or expand the tag under the cursor (a feed's
    /// own group when on a feed).
    fn toggle_fold(&mut self) -> Result<()> {
        if self.view() != &View::Feeds {
            return Ok(());
        }
        let name = match self.selected_key() {
            Some(Key::Tag(name)) => name,
            Some(Key::Feed(_, Some(name))) => name,
            _ => {
                self.status = Some("not under a tag".into());
                return Ok(());
            }
        };
        let collapsed = self.db.collapsed_tags()?.contains(&name);
        self.db.set_collapsed(&name, !collapsed)?;
        // Collapsing from a feed row moves the cursor to its tag.
        self.load(Some(Key::Tag(name)))
    }

    /// Feed list: collapse every tag, or expand them all if they already
    /// are.
    fn toggle_fold_all(&mut self) -> Result<()> {
        if self.view() != &View::Feeds {
            return Ok(());
        }
        // All feed tags, not just those matching an active filter. Other
        // tags may be collapsed too (from when they were on a feed).
        let tags: HashSet<String> = self.db.feeds()?.into_iter().flat_map(|f| f.tags).collect();
        let collapse = !tags.is_subset(&self.db.collapsed_tags()?);
        for name in &tags {
            self.db.set_collapsed(name, collapse)?;
        }
        let keep = match (collapse, self.selected_key()) {
            (true, Some(Key::Feed(_, Some(name)))) => Some(Key::Tag(name)),
            (_, key) => key,
        };
        self.load(keep)
    }

    /// Mark read: the feed or tag under the cursor in the feed list and
    /// Tags tab, else the entries the list shows (the list being read
    /// from, in the reader).
    fn mark_all_read(&mut self) -> Result<()> {
        let (n, what) = match self.view().list_kind() {
            ListKind::Feeds | ListKind::Tags => {
                if let Some(name) = self.selected_tag() {
                    (self.db.mark_tag_read(&name)?, name)
                } else if let Some(feed) = self.current_feed() {
                    (self.db.mark_feed_read(feed.id)?, feed.title)
                } else {
                    return Ok(());
                }
            }
            ListKind::Entries | ListKind::Reader => {
                let ids: Vec<i64> = self
                    .entries
                    .iter()
                    .filter(|e| !e.read)
                    .map(|e| e.id)
                    .collect();
                let n = self.db.mark_read(&ids)?;
                for e in self.entries.iter_mut().chain(&mut self.loaded.entries) {
                    if ids.contains(&e.id) {
                        e.read = true;
                    }
                }
                (n, "this list".to_string())
            }
        };
        self.status = Some(format!("marked {n} entries read in {what}"));
        self.refresh_counts()
    }

    /// Reload the view, or in the reader just the counts (it isn't
    /// reloaded out from under the user).
    fn refresh_counts(&mut self) -> Result<()> {
        if self.view().list_kind() == ListKind::Reader {
            self.stats = self.db.stats()?;
            self.loaded.feeds = self.db.feed_summaries()?;
            self.feeds = self.loaded.feeds.clone();
            Ok(())
        } else {
            self.reload()
        }
    }

    fn open(&mut self) -> Result<()> {
        match self.view() {
            View::Tags => {
                if let Some(t) = self.tags.get(self.selected) {
                    let view = View::Tag {
                        name: t.summary.name.clone(),
                    };
                    let cursor = self.selected_key();
                    self.selected = 0;
                    self.push_with_cursor(view, cursor)?;
                }
            }
            View::Feeds => {
                let view = match self.rows.get(self.selected) {
                    Some(FeedRow::Tag { name, .. }) => View::Tag { name: name.clone() },
                    Some(FeedRow::Feed(s, _)) => View::Entries { feed_id: s.feed.id },
                    None => return Ok(()),
                };
                let cursor = self.selected_key();
                self.selected = 0;
                self.push_with_cursor(view, cursor)?;
            }
            View::Dashboard
            | View::Starred
            | View::Entries { .. }
            | View::Tag { .. }
            | View::Search { .. } => {
                // `selected` keeps pointing into the list while reading, so
                // next/previous can step through it.
                if let Some(e) = self.entries.get(self.selected) {
                    let entry_id = e.id;
                    self.mark_read(entry_id, true)?;
                    self.push(View::Reader { entry_id })?;
                }
            }
            View::Reader { .. } => {}
        }
        Ok(())
    }

    /// In the reader, show the entry `forward` (next) or back (previous) in
    /// the list the reader was opened from, marking it read.
    fn step_reader(&mut self, forward: bool) -> Result<()> {
        let target = if forward {
            self.selected.checked_add(1)
        } else {
            self.selected.checked_sub(1)
        };
        let target = target.filter(|&i| i < self.entries.len());
        self.read_at(target, if forward { "last entry" } else { "first entry" })
    }

    /// Show the entry at `index` of the list in the reader, marking it read,
    /// or show `none` in the status line if there is no such entry.
    fn read_at(&mut self, index: Option<usize>, none: &str) -> Result<()> {
        let Some(i) = index else {
            self.status = Some(none.into());
            return Ok(());
        };
        let entry_id = self.entries[i].id;
        self.selected = i;
        self.mark_read(entry_id, true)?;
        self.pop_view();
        self.push(View::Reader { entry_id })
    }

    /// Set an entry's read state in the database and in `entries`, which
    /// isn't reloaded while the reader steps through it.
    fn mark_read(&mut self, entry_id: i64, read: bool) -> Result<()> {
        self.db.set_read(entry_id, read)?;
        for list in [&mut self.entries, &mut self.loaded.entries] {
            if let Some(e) = list.iter_mut().find(|e| e.id == entry_id) {
                e.read = read;
                e.archived &= read;
            }
        }
        Ok(())
    }

    /// The next row after the cursor with something unread: an unread entry,
    /// or in the feed list a feed or tag with unread entries.
    fn next_unread(&self) -> Option<usize> {
        (self.selected + 1..self.list_len()).find(|&i| self.row(i).is_some_and(|r| r.unread()))
    }

    /// Queue feeds whose last fetch is older than the configured refresh
    /// interval. Does nothing when auto-refresh is disabled.
    pub fn queue_due(&mut self, now: DateTime<Utc>) -> Result<()> {
        let interval = i64::try_from(self.config.general.refresh_interval_mins)
            .ok()
            .filter(|&mins| mins > 0)
            .and_then(TimeDelta::try_minutes);
        if let Some(interval) = interval {
            self.queue_older_than(now, interval)?;
        }
        Ok(())
    }

    /// For `refresh_on_start`: refresh feeds not fetched in the last few
    /// minutes, so restarting dear doesn't refetch everything each time.
    pub fn queue_startup(&mut self, now: DateTime<Utc>) -> Result<()> {
        if self.config.general.refresh_on_start {
            self.queue_older_than(now, TimeDelta::minutes(10))?;
        }
        Ok(())
    }

    /// Queue feeds last fetched more than `age` ago, skipping feeds that are
    /// gone or backing off.
    fn queue_older_than(&mut self, now: DateTime<Utc>, age: TimeDelta) -> Result<()> {
        let Some(cutoff) = now.checked_sub_signed(age) else {
            return Ok(());
        };
        let due = self.db.feeds()?.into_iter().filter(|f| {
            !f.gone
                && f.next_fetch_after.is_none_or(|t| t <= now)
                && f.last_fetched.is_none_or(|t| t <= cutoff)
        });
        self.refresh_queue.extend(due);
        Ok(())
    }

    /// Queue feeds the user asked to refresh.
    fn refresh_now(&mut self, feeds: impl IntoIterator<Item = Feed>) {
        for feed in feeds {
            self.requested.insert(feed.id);
            self.refresh_queue.push(feed);
        }
    }

    /// Feeds for a manual "refresh all": everything except feeds that are
    /// gone. Backoff is ignored, since the user asked.
    fn live_feeds(&self) -> Result<Vec<Feed>> {
        Ok(self.db.feeds()?.into_iter().filter(|f| !f.gone).collect())
    }

    /// Delete old read entries if `delete_read_after_days` is set, returning
    /// how many were deleted (0 when cleanup is off). Returns `None` when
    /// skipped because the reader is open: it steps through a list that may
    /// contain them, so the caller should retry later.
    pub fn cleanup(&mut self, now: DateTime<Utc>) -> Result<Option<usize>> {
        let Some(cutoff) = self.config.general.delete_read_before(now) else {
            return Ok(Some(0));
        };
        if matches!(self.view(), View::Reader { .. }) {
            return Ok(None);
        }
        let n = self.db.delete_old_read(cutoff)?;
        if n > 0 {
            self.status = Some(format!("cleaned up {n} old archived entries"));
            self.reload()?;
        }
        Ok(Some(n))
    }

    /// Store a fetched article page (see `refresh::store_page`), quietly.
    /// (In the reader, a reload refreshes the open entry's tags and keeps
    /// the scroll position.)
    pub fn apply_page(&mut self, job: &PageJob, result: Result<Vec<Suggestion>>) -> Result<()> {
        self.store_page(job, result)?;
        self.refresh_view()
    }

    /// `apply_page` without updating the view (see `refresh_view`).
    pub fn store_page(&mut self, job: &PageJob, result: Result<Vec<Suggestion>>) -> Result<()> {
        if refresh::store_page(&self.db, &self.tagger, job, result)? > 0 {
            self.stale = true;
        }
        Ok(())
    }

    /// Bring the view up to date after background results were stored, once
    /// for however many there were. The reader isn't reloaded out from
    /// under the user; only the counts are.
    pub fn refresh_view(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.stale) {
            return Ok(());
        }
        self.refresh_counts()
    }

    /// Drain the refresh queue, returning the feeds to fetch now. Feeds that
    /// are already being fetched (or queued twice) are skipped.
    pub fn start_refreshes(&mut self) -> Vec<Feed> {
        let queue = std::mem::take(&mut self.refresh_queue);
        queue
            .into_iter()
            .filter(|f| self.in_flight.insert(f.id))
            .collect()
    }

    /// Store the result of fetching `feed`. Called by the event loop when a
    /// background fetch finishes.
    pub fn apply_fetch(&mut self, feed: &Feed, result: FetchResult) -> Result<()> {
        self.store_fetch(feed, result)?;
        self.refresh_view()
    }

    /// `apply_fetch` without updating the view (see `refresh_view`).
    pub fn store_fetch(&mut self, feed: &Feed, result: FetchResult) -> Result<()> {
        self.in_flight.remove(&feed.id);
        // Taken first, so a failed store doesn't leave it behind.
        let requested = self.requested.remove(&feed.id);
        self.stale = true;
        let report = refresh::store(
            &mut self.db,
            &self.plugins,
            &self.tagger,
            feed,
            result,
            Utc::now(),
        )?;
        if let Some(report) = &report {
            self.page_queue.extend(report.pages.iter().cloned());
        }
        // Auto-refreshes only speak up when something happened.
        if let Some(report) = report.filter(|r| requested || r.is_news()) {
            // Use the stored title: it may be user-set or just learned.
            let title = self
                .db
                .feed(feed.id)?
                .map_or_else(|| feed.title.clone(), |f| f.title);
            self.status = Some(format!("{title}: {}", report.describe()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{SAMPLE_RSS, parse};

    /// A successful fetch of `feed` returning `xml`.
    fn fetched(feed: &Feed, xml: impl AsRef<str>) -> FetchResult {
        let parsed = parse(xml.as_ref().as_bytes(), &feed.url)?;
        Ok(crate::feed::Response::ok(&feed.url, parsed))
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::from(KeyCode::Char(c))
    }

    fn app() -> App {
        let db = Db::open_in_memory().unwrap();
        App::new(db, Registry::default(), Config::default()).unwrap()
    }

    fn app_with_feed() -> (App, Feed) {
        let mut app = app();
        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        (app, feed)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(c));
        }
    }

    #[test]
    fn configured_keys_drive_the_app() {
        let db = Db::open_in_memory().unwrap();
        let mut config = Config::default();
        config.keys.insert("down".into(), vec!["x".into()]);
        let mut app = App::new(db, Registry::default(), config).unwrap();
        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        app.handle_key(key('j'));
        assert_eq!(app.selected, 0, "j no longer moves down");
        app.handle_key(key('x'));
        assert_eq!(app.selected, 1);

        let mut config = Config::default();
        config.keys.insert("down".into(), vec!["Nope-x".into()]);
        let err = App::new(Db::open_in_memory().unwrap(), Registry::default(), config)
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("invalid [keys]"));
    }

    #[test]
    fn add_feed_via_form() {
        let mut app = app();
        app.handle_key(key('a'));
        assert!(matches!(app.mode, Mode::Form(_)));
        type_str(&mut app, "https://x.test/feed");
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        type_str(&mut app, "X");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        let feeds = app.db.feeds().unwrap();
        assert_eq!(feeds[0].url, "https://x.test/feed");
        assert_eq!(feeds[0].title, "X");
        assert_eq!(app.refresh_queue.len(), 1, "new feed queued for refresh");
    }

    #[test]
    fn edit_and_delete_feed() {
        let (mut app, feed) = app_with_feed();
        app.handle_key(key('2'));
        assert_eq!(app.view(), &View::Feeds);
        app.handle_key(key('e'));
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_u);
        type_str(&mut app, "Renamed");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.db.feed(feed.id).unwrap().unwrap().title, "Renamed");

        app.handle_key(key('d'));
        app.handle_key(key('n'));
        assert_eq!(app.feeds.len(), 1, "n cancels");
        app.handle_key(key('d'));
        app.handle_key(key('y'));
        assert!(app.feeds.is_empty());
    }

    #[test]
    fn dashboard_reading_marks_read() {
        let (mut app, _) = app_with_feed();
        assert_eq!(app.view(), &View::Dashboard);
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.stats.unread, 2);

        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(app.view(), View::Reader { .. }));
        assert!(app.reader.as_ref().unwrap().text.contains("world"));
        app.handle_key(key('j'));
        assert_eq!(app.scroll, 1);

        app.handle_key(key('h'));
        assert_eq!(app.view(), &View::Dashboard);
        assert_eq!(app.entries.len(), 2, "read entries stay on the dashboard");
        assert_eq!(
            app.stats.inbox, 2,
            "the tab counts the inbox, not just unread"
        );
        assert!(app.entries[0].read);
        assert_eq!(app.stats.unread, 1);
        assert_eq!(app.stats.lifetime_read, 1);
    }

    #[test]
    fn feed_entries_and_mark_all() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        assert!(matches!(app.view(), View::Entries { .. }));
        assert_eq!(app.entries.len(), 2);
        app.handle_key(key('m'));
        assert!(app.entries[0].read);
        assert_eq!(app.selected, 1, "toggle advances cursor");
        app.handle_key(key('M'));
        assert_eq!(app.stats.unread, 0);
        app.handle_key(key('q'));
        assert_eq!(app.view(), &View::Feeds);
        assert!(!app.should_quit);
        app.handle_key(key('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn reader_steps_through_list() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        let ids: Vec<_> = app.entries.iter().map(|e| e.id).collect();

        app.handle_key(key('l'));
        app.handle_key(key('j'));
        app.handle_key(key('J'));
        assert_eq!(app.view(), &View::Reader { entry_id: ids[1] });
        assert_eq!(app.scroll, 0, "scroll resets for the new entry");
        assert!(app.reader.as_ref().unwrap().entry.read);
        assert_eq!(
            app.stack.len(),
            3,
            "stepping replaces the reader, not stacks it"
        );

        app.handle_key(key('n'));
        assert_eq!(app.status.as_deref(), Some("last entry"));
        assert_eq!(app.view(), &View::Reader { entry_id: ids[1] });

        app.handle_key(key('K'));
        assert_eq!(app.view(), &View::Reader { entry_id: ids[0] });
        app.handle_key(key('p'));
        assert_eq!(app.status.as_deref(), Some("first entry"));

        app.handle_key(key('J'));
        app.handle_key(key('h'));
        assert_eq!(app.selected, 1, "back to the list on the last entry read");
    }

    #[test]
    fn archiving_from_the_dashboard() {
        let (mut app, feed) = app_with_feed();
        let more = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>c</guid><title>C</title></item></channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, more)).unwrap();
        assert_eq!(app.entries.len(), 3);
        app.handle_key(key('j'));
        let next = app.entries[2].id;

        // x in the reader archives and goes back; the cursor lands on the
        // entry that followed it.
        app.handle_key(key('l'));
        app.handle_key(key('x'));
        assert_eq!(app.view(), &View::Dashboard);
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.entries[app.selected].id, next);
        assert_eq!(app.status.as_deref(), Some("archived"));

        // x in a list archives an unread entry and marks it read.
        app.handle_key(key('g'));
        let first = app.entries[0].id;
        app.handle_key(key('x'));
        assert_eq!(app.entries.len(), 1);
        let e = app.db.entry(first).unwrap().unwrap();
        assert!(e.archived && e.read);

        // Archived entries are still in the feed's list, marked, and can be
        // brought back with x or by marking them unread.
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        assert_eq!(app.entries.len(), 3);
        let i = app.entries.iter().position(|e| e.id == first).unwrap();
        app.selected = i;
        app.handle_key(key('x'));
        assert!(!app.db.entry(first).unwrap().unwrap().archived);
        app.handle_key(key('1'));
        assert_eq!(app.entries.len(), 2);
    }

    #[test]
    fn archiving_from_a_feed_reader_moves_to_the_next_entry() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        let ids: Vec<_> = app.entries.iter().map(|e| e.id).collect();
        app.handle_key(key('l'));
        app.handle_key(key('x'));
        assert!(matches!(app.view(), View::Entries { .. }));
        assert_eq!(app.entries[app.selected].id, ids[1], "on the next entry");
        assert!(
            app.entries[0].archived,
            "still listed in the feed, archived"
        );

        // Un-archiving from the reader keeps you reading.
        app.selected = 0;
        app.handle_key(key('l'));
        app.handle_key(key('x'));
        assert!(matches!(app.view(), View::Reader { .. }));
        assert!(!app.reader.as_ref().unwrap().entry.archived);
        assert_eq!(app.status.as_deref(), Some("un-archived"));
    }

    #[test]
    fn leaving_search_restores_the_cursor() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('j'));
        let on = app.entries[1].id;
        for query in ["post", "o"] {
            app.handle_key(key('s'));
            type_str(&mut app, query);
            app.handle_key(KeyEvent::from(KeyCode::Enter));
            app.handle_key(key('g'));
        }
        app.handle_key(key('h'));
        assert_eq!(app.view(), &View::Dashboard);
        assert_eq!(app.entries[app.selected].id, on);
    }

    #[test]
    fn archive_all_confirms_and_respects_filter() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('/'));
        type_str(&mut app, "first");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        app.handle_key(key('X'));
        let Mode::Confirm { prompt, .. } = &app.mode else {
            panic!("expected a confirmation");
        };
        assert!(prompt.contains("Archive 1 entries (1 unread)"), "{prompt}");
        app.handle_key(key('n'));
        assert_eq!(app.stats.unread, 2, "n cancels");

        app.handle_key(key('X'));
        app.handle_key(key('y'));
        app.handle_key(key('h'));
        assert_eq!(app.entries.len(), 1, "only the filtered entry was archived");
        assert_eq!(app.entries[0].title, "Second post");

        app.handle_key(key('X'));
        app.handle_key(key('y'));
        assert!(app.entries.is_empty());
        app.handle_key(key('X'));
        assert_eq!(app.mode, Mode::Normal, "nothing left to archive");
    }

    /// Dashboard with First post (unread), C (read), Second post (unread).
    fn app_with_read_in_middle() -> App {
        let (mut app, feed) = app_with_feed();
        let c = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>c</guid><title>C</title></item></channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, c)).unwrap();
        let c_id = app.entries.iter().find(|e| e.title == "C").unwrap().id;
        app.db.set_read(c_id, true).unwrap();
        app.reload().unwrap();
        let titles: Vec<_> = app.entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, vec!["First post", "C", "Second post"]);
        app
    }

    #[test]
    fn next_unread_in_reader() {
        let mut app = app_with_read_in_middle();
        let title = |app: &App| app.reader.as_ref().unwrap().entry.title.clone();
        app.handle_key(key('l'));
        app.handle_key(key('N'));
        assert_eq!(title(&app), "Second post", "skips the read entry");
        assert!(app.reader.as_ref().unwrap().entry.read);
        app.handle_key(key('N'));
        assert_eq!(app.status.as_deref(), Some("no more unread"));
        assert_eq!(title(&app), "Second post");

        // Entries read during this reader session count as read.
        app.handle_key(key('g'));
        app.handle_key(key('K'));
        app.handle_key(key('K'));
        assert_eq!(title(&app), "First post");
        app.handle_key(key('N'));
        assert_eq!(app.status.as_deref(), Some("no more unread"));

        // Marking one unread again makes it a target.
        app.handle_key(key('J'));
        app.handle_key(key('J'));
        app.handle_key(key('m'));
        app.handle_key(key('K'));
        app.handle_key(key('K'));
        app.handle_key(key('N'));
        assert_eq!(title(&app), "Second post");
    }

    #[test]
    fn next_unread_in_lists() {
        let mut app = app_with_read_in_middle();
        app.handle_key(key('N'));
        assert_eq!(app.entries[app.selected].title, "Second post");
        app.handle_key(key('N'));
        assert_eq!(app.status.as_deref(), Some("no more unread"));
        assert_eq!(app.entries[app.selected].title, "Second post");

        // In the feed list it jumps to feeds / tags with unread entries.
        let empty = app
            .db
            .add_feed("https://empty.example/rss", "AAA empty")
            .unwrap();
        app.handle_key(key('2'));
        assert!(matches!(&app.rows[0], FeedRow::Feed(s, _) if s.feed.id == empty.id));
        app.handle_key(key('N'));
        assert!(matches!(&app.rows[app.selected], FeedRow::Feed(s, _) if s.unread > 0));
    }

    #[test]
    fn next_prev_move_in_lists() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('J'));
        assert_eq!(app.selected, 1);
        app.handle_key(key('K'));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn filter_narrows_live() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('/'));
        type_str(&mut app, "FIRST");
        assert!(matches!(
            &app.mode,
            Mode::Prompt {
                kind: Prompt::Filter,
                ..
            }
        ));
        assert_eq!(app.entries.len(), 1, "narrows while typing");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.entries.len(), 1, "Enter keeps the filter");

        app.handle_key(key('h'));
        assert_eq!(app.filter, "");
        assert_eq!(app.entries.len(), 2, "back clears the filter first");

        app.handle_key(key('/'));
        type_str(&mut app, "zzz");
        assert!(app.entries.is_empty());
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!((app.filter.as_str(), app.entries.len()), ("", 2));
    }

    #[test]
    fn filter_applies_to_reader_and_clears_on_switch() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('/'));
        type_str(&mut app, "second");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        app.handle_key(key('l'));
        app.handle_key(key('J'));
        assert_eq!(
            app.status.as_deref(),
            Some("last entry"),
            "only filtered entries"
        );
        app.handle_key(key('/'));
        assert_eq!(app.mode, Mode::Normal, "no filtering from the reader");
        app.handle_key(key('h'));
        assert_eq!(app.filter, "second", "kept when returning from the reader");

        app.handle_key(key('2'));
        assert_eq!(app.filter, "");
        app.handle_key(key('/'));
        type_str(&mut app, "example.com");
        assert_eq!(app.rows.len(), 1, "feeds match by URL");
        type_str(&mut app, "x");
        assert!(app.feeds.is_empty());
    }

    #[test]
    fn search_all_entries() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        assert!(app.entries.is_empty(), "everything archived");

        app.handle_key(key('s'));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.view(), &View::Dashboard, "empty query does nothing");

        app.handle_key(key('s'));
        type_str(&mut app, "world");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        let View::Search { query } = app.view() else {
            panic!("expected search view");
        };
        assert_eq!(query, "world");
        assert_eq!(app.entries.len(), 1, "matches content of read entries");
        assert_eq!(app.entries[0].title, "First post");

        app.handle_key(key('s'));
        type_str(&mut app, "post");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.stack.len(), 2, "new search replaces the old one");

        app.handle_key(key('l'));
        assert!(matches!(app.view(), View::Reader { .. }));
        app.handle_key(key('h'));
        app.handle_key(key('h'));
        assert_eq!(app.view(), &View::Dashboard);
    }

    #[test]
    fn starring_entries() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('f'));
        assert!(app.entries[0].starred, "star from a list");
        let starred_id = app.entries[0].id;

        app.handle_key(key('j'));
        app.handle_key(key('l'));
        app.handle_key(key('f'));
        assert!(
            app.reader.as_ref().unwrap().entry.starred,
            "star from the reader"
        );
        app.handle_key(key('h'));
        assert_eq!(app.stats.starred, 2);

        app.handle_key(key('3'));
        assert_eq!(app.view(), &View::Starred);
        assert_eq!(app.entries.len(), 2, "starred view includes read entries");

        // Unstarring from the starred view drops it and keeps the cursor sane.
        app.handle_key(key('G'));
        app.handle_key(key('f'));
        assert_eq!(app.entries.len(), 1);
        assert_eq!(app.entries[app.selected].id, starred_id);

        app.handle_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(app.view(), &View::Tags);
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(
            app.view(),
            &View::Dashboard,
            "Tab cycles back to the dashboard"
        );
    }

    /// Two feeds tagged "Tech", one untagged; returns (app, unfiled, tech feeds).
    fn app_with_tags() -> (App, Feed, [Feed; 2]) {
        let (mut app, unfiled) = app_with_feed();
        let a = app.db.add_feed("https://a.example/rss", "A").unwrap();
        let b = app.db.add_feed("https://b.example/rss", "B").unwrap();
        for f in [&a, &b] {
            app.db.set_feed_tags(f.id, &["Tech".into()]).unwrap();
        }
        let item = |g: &str| {
            format!(
                "<rss version=\"2.0\"><channel><title>x</title>\
                 <item><guid>{g}</guid><title>{g}</title></item></channel></rss>"
            )
        };
        app.apply_fetch(&a, fetched(&a, item("a1"))).unwrap();
        app.apply_fetch(&b, fetched(&b, item("b1"))).unwrap();
        app.handle_key(key('2'));
        (app, unfiled, [a, b])
    }

    #[test]
    fn feed_list_groups_by_tag() {
        let (app, unfiled, [a, b]) = app_with_tags();
        let ids = |r: &FeedRow| match r {
            FeedRow::Tag {
                name,
                unread,
                total,
                ..
            } => format!("{name} {unread}/{total}"),
            FeedRow::Feed(s, _) => s.feed.id.to_string(),
        };
        let rows: Vec<_> = app.rows.iter().map(ids).collect();
        assert_eq!(
            rows,
            vec![
                unfiled.id.to_string(),
                "Tech 2/2".into(),
                a.id.to_string(),
                b.id.to_string()
            ]
        );
    }

    #[test]
    fn open_tag_and_act_on_it() {
        let (mut app, _, _) = app_with_tags();
        app.handle_key(key('j'));
        app.handle_key(key('r'));
        assert_eq!(
            app.start_refreshes().len(),
            2,
            "r on a tag refreshes its feeds"
        );

        app.handle_key(key('l'));
        assert_eq!(
            app.view(),
            &View::Tag {
                name: "Tech".into()
            }
        );
        assert_eq!(app.entries.len(), 2, "entries from every feed in the tag");
        app.handle_key(key('M'));
        assert!(app.entries.iter().all(|e| e.read));
        assert_eq!(app.stats.unread, 2, "other feeds untouched");

        app.handle_key(key('h'));
        assert_eq!(app.view(), &View::Feeds);
        assert!(
            matches!(&app.rows[app.selected], FeedRow::Tag { name, .. } if name == "Tech"),
            "cursor back on the tag row"
        );
        app.handle_key(key('d'));
        assert!(
            matches!(app.mode, Mode::Normal),
            "tags aren't deleted with d"
        );
        assert_eq!(app.db.feeds().unwrap().len(), 3);
    }

    #[test]
    fn rename_and_remove_tag() {
        let (mut app, _, _) = app_with_tags();
        app.handle_key(key('j'));
        app.handle_key(key('e'));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_u);
        type_str(&mut app, "Rust");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(&app.rows[app.selected], FeedRow::Tag { name, .. } if name == "Rust"),
            "cursor follows the renamed tag"
        );

        app.handle_key(key('e'));
        app.handle_key(ctrl_u);
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.rows.iter().all(|r| matches!(r, FeedRow::Feed(..))));
        assert!(app.db.feeds().unwrap().iter().all(|f| f.tags.is_empty()));
    }

    #[test]
    fn form_sets_tags() {
        let (mut app, _, [a, _]) = app_with_tags();
        // Adding while on a tag row pre-fills that tag.
        app.handle_key(key('j'));
        app.handle_key(key('a'));
        type_str(&mut app, "https://c.example/rss");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        let c = app
            .db
            .feeds()
            .unwrap()
            .into_iter()
            .find(|f| f.title.contains("c.example"));
        assert_eq!(c.unwrap().tags, vec!["Tech"]);

        // Editing a feed: Shift-Tab from URL wraps to the tags field.
        let row = app
            .rows
            .iter()
            .position(|r| matches!(r, FeedRow::Feed(s, _) if s.feed.id == a.id))
            .unwrap();
        app.selected = row;
        app.handle_key(key('e'));
        app.handle_key(KeyEvent::from(KeyCode::BackTab));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_u);
        type_str(&mut app, "News, #rust ,news");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            app.db.feed(a.id).unwrap().unwrap().tags,
            vec!["News", "rust"]
        );
        // The form shows the current tags when editing again.
        app.handle_key(key('e'));
        let Mode::Form(form) = &app.mode else {
            panic!("expected the form")
        };
        assert_eq!(form.tags, "News, rust");
    }

    #[test]
    fn a_feed_with_several_tags_is_listed_under_each() {
        let (mut app, _, [a, b]) = app_with_tags();
        app.db
            .set_feed_tags(a.id, &["Tech".into(), "Rust".into()])
            .unwrap();
        app.reload().unwrap();
        let shown: Vec<String> = app
            .rows
            .iter()
            .map(|r| match r {
                FeedRow::Tag { name, unread, .. } => format!("#{name} {unread}"),
                FeedRow::Feed(s, _) => s.feed.title.clone(),
            })
            .collect();
        assert_eq!(
            shown,
            vec!["Sample Feed", "#Rust 1", "A", "#Tech 2", "A", "B"]
        );

        // The cursor stays in the tag group it was in across a reload.
        let under_tech = app
            .rows
            .iter()
            .position(
                |r| matches!(r, FeedRow::Feed(s, Some(t)) if s.feed.id == a.id && t == "Tech"),
            )
            .unwrap();
        app.selected = under_tech;
        app.reload().unwrap();
        assert_eq!(app.selected, under_tech);
        // ...and when coming back from the feed.
        app.handle_key(key('l'));
        app.handle_key(key('h'));
        assert_eq!(app.selected, under_tech);

        // Opening a tag shows entries from all its feeds.
        app.selected = 1;
        app.handle_key(key('l'));
        assert_eq!(
            app.view(),
            &View::Tag {
                name: "Rust".into()
            }
        );
        assert_eq!(app.entries.len(), 1);
        let _ = b;
    }

    #[test]
    fn collapse_and_expand_tags() {
        let (mut app, _, [a, _]) = app_with_tags();
        let shown = |app: &App| -> Vec<String> {
            app.rows
                .iter()
                .map(|r| match r {
                    FeedRow::Tag {
                        name, collapsed, ..
                    } => format!("{}{name}", if *collapsed { "+" } else { "-" }),
                    FeedRow::Feed(s, _) => s.feed.title.clone(),
                })
                .collect()
        };
        assert_eq!(shown(&app), vec!["Sample Feed", "-Tech", "A", "B"]);

        // z on a feed collapses its tag and moves the cursor there.
        app.selected = 2;
        app.handle_key(key('z'));
        assert_eq!(shown(&app), vec!["Sample Feed", "+Tech"]);
        assert_eq!(app.selected, 1);
        assert!(
            app.db.collapsed_tags().unwrap().contains("Tech"),
            "persisted"
        );
        assert!(
            matches!(&app.rows[1], FeedRow::Tag { unread: 2, .. }),
            "counts still shown when collapsed"
        );

        // A collapsed tag still opens.
        app.handle_key(key('l'));
        assert_eq!(app.entries.len(), 2);
        app.handle_key(key('h'));

        // Filtering shows matches inside collapsed tags.
        app.handle_key(key('/'));
        type_str(&mut app, "a");
        assert!(shown(&app).contains(&"A".to_string()));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(shown(&app), vec!["Sample Feed", "+Tech"]);

        app.handle_key(key('z'));
        assert_eq!(shown(&app), vec!["Sample Feed", "-Tech", "A", "B"]);

        // z on an unfiled feed does nothing.
        app.selected = 0;
        app.handle_key(key('z'));
        assert_eq!(app.status.as_deref(), Some("not under a tag"));

        // Z collapses all, then expands all; the cursor follows its tag.
        let b_row = 3;
        app.selected = b_row;
        app.db.set_feed_tags(a.id, &["Other".into()]).unwrap();
        app.reload().unwrap();
        app.handle_key(key('Z'));
        assert_eq!(shown(&app), vec!["Sample Feed", "+Other", "+Tech"]);
        assert!(matches!(&app.rows[app.selected], FeedRow::Tag { name, .. } if name == "Tech"));
        app.handle_key(key('Z'));
        assert_eq!(
            shown(&app),
            vec!["Sample Feed", "-Other", "A", "-Tech", "B"]
        );

        // Not a feed-list key elsewhere.
        app.handle_key(key('1'));
        app.handle_key(key('Z'));
        assert!(app.db.collapsed_tags().unwrap().is_empty());
    }

    #[test]
    fn fold_all_while_filtering_toggles() {
        let (mut app, _, _) = app_with_tags();
        app.handle_key(key('/'));
        type_str(&mut app, "a");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        app.handle_key(key('Z'));
        assert!(app.db.collapsed_tags().unwrap().contains("Tech"));
        app.handle_key(key('Z'));
        assert!(
            app.db.collapsed_tags().unwrap().is_empty(),
            "second Z expands"
        );
    }

    #[test]
    fn filter_matches_tag_name() {
        let (mut app, _, _) = app_with_tags();
        app.handle_key(key('/'));
        type_str(&mut app, "tech");
        assert_eq!(app.rows.len(), 3, "tag header plus its two feeds");
    }

    #[test]
    fn navigation_is_clamped() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('k'));
        assert_eq!(app.selected, 0);
        app.handle_key(key('G'));
        assert_eq!(app.selected, 1);
        app.handle_key(key('j'));
        assert_eq!(app.selected, 1);
        app.handle_key(key('g'));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn refresh_queues() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('R'));
        assert_eq!(app.refresh_queue.len(), 1);
    }

    #[test]
    fn in_flight_feeds_are_not_fetched_twice() {
        let (mut app, feed) = app_with_feed();
        app.handle_key(key('R'));
        app.handle_key(key('R'));
        assert_eq!(app.start_refreshes().len(), 1);
        app.handle_key(key('R'));
        assert!(app.start_refreshes().is_empty(), "still in flight");
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        assert!(app.in_flight.is_empty());
        app.handle_key(key('R'));
        assert_eq!(app.start_refreshes().len(), 1);
    }

    #[test]
    fn queue_due_respects_interval() {
        let (mut app, _) = app_with_feed();
        let never = app.db.add_feed("https://never.example/rss", "").unwrap();
        let now = Utc::now();

        app.queue_due(now).unwrap();
        let ids: Vec<_> = app.start_refreshes().iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![never.id], "only the never-fetched feed is due");
        app.in_flight.clear();

        app.queue_due(now + TimeDelta::minutes(31)).unwrap();
        assert_eq!(
            app.start_refreshes().len(),
            2,
            "both due after the interval"
        );
        app.in_flight.clear();

        app.config.general.refresh_interval_mins = 0;
        app.queue_due(now + TimeDelta::days(1)).unwrap();
        assert!(app.refresh_queue.is_empty(), "0 disables auto-refresh");
    }

    #[test]
    fn cleanup_respects_config_and_reader() {
        let (mut app, feed) = app_with_feed();
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        app.handle_key(key('2'));
        let later = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>other</guid><title>Other</title></item></channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, later)).unwrap();
        let far_future = Utc::now() + TimeDelta::days(3650);

        assert_eq!(app.cleanup(far_future).unwrap(), Some(0), "off by default");
        app.config.general.delete_read_after_days = 30;
        app.handle_key(key('l'));
        app.handle_key(key('l'));
        assert!(matches!(app.view(), View::Reader { .. }));
        assert_eq!(
            app.cleanup(far_future).unwrap(),
            None,
            "skipped while reading"
        );
        app.handle_key(key('h'));

        assert_eq!(app.cleanup(far_future).unwrap(), Some(2));
        let left: Vec<_> = app.entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(left, vec!["Other"], "list reloaded; unread entry kept");
        assert!(
            app.status
                .as_deref()
                .unwrap()
                .contains("cleaned up 2 old archived")
        );

        // Refreshing a feed that still lists them doesn't bring them back.
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        assert_eq!(app.entries.len(), 1);
    }

    #[test]
    fn only_web_links_are_opened() {
        for ok in ["https://example.com/a", "HTTP://x"] {
            assert!(is_web_url(ok), "{ok}");
        }
        for bad in [
            "file:///Applications/Calculator.app",
            "-a Calculator",
            "javascript:alert(1)",
            "https://",
            "ftp://x",
            "",
        ] {
            assert!(!is_web_url(bad), "{bad}");
        }
        let (mut app, feed) = app_with_feed();
        let evil = "<rss version=\"2.0\"><channel><title>t</title><item><guid>e</guid>\
            <title>Evil</title><pubDate>Mon, 02 Nov 2099 10:00:00 GMT</pubDate>\
            <link>file:///etc/passwd</link></item></channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, evil)).unwrap();
        assert_eq!(app.entries[0].title, "Evil");
        app.selected = 0;
        app.handle_key(key('o'));
        assert_eq!(app.open_request, None);
        assert_eq!(app.status.as_deref(), Some("refusing to open non-web link"));
    }

    #[test]
    fn fetch_error_recorded() {
        let (mut app, feed) = app_with_feed();
        app.apply_fetch(&feed, Err(anyhow::anyhow!("boom")))
            .unwrap();
        let f = app.db.feed(feed.id).unwrap().unwrap();
        assert_eq!(f.last_error.as_deref(), Some("boom"));
        assert_eq!(f.title, "Sample Feed", "title learned from first fetch");
        assert!(
            app.status
                .as_deref()
                .unwrap()
                .starts_with("Sample Feed: boom; next try after")
        );
    }

    #[test]
    fn auto_refresh_skips_gone_and_backing_off_feeds() {
        let (mut app, feed) = app_with_feed();
        let gone = app.db.add_feed("https://gone.example/rss", "").unwrap();
        app.db.mark_gone(gone.id, "gone").unwrap();
        let now = Utc::now();
        app.db
            .record_failure(feed.id, "boom", now + TimeDelta::hours(2))
            .unwrap();

        app.queue_due(now + TimeDelta::hours(1)).unwrap();
        assert!(
            app.start_refreshes().is_empty(),
            "gone, and backing off for an hour more"
        );
        app.queue_due(now + TimeDelta::hours(3)).unwrap();
        let ids: Vec<_> = app.start_refreshes().iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![feed.id]);
        app.in_flight.clear();

        // Manual refresh ignores backoff but still skips gone feeds...
        app.handle_key(key('R'));
        assert_eq!(app.start_refreshes().len(), 1);
        app.in_flight.clear();
        // ...unless you refresh that one feed.
        app.handle_key(key('2'));
        app.selected = app
            .rows
            .iter()
            .position(|r| matches!(r, FeedRow::Feed(s, _) if s.feed.id == gone.id))
            .unwrap();
        app.handle_key(key('r'));
        assert_eq!(app.start_refreshes()[0].id, gone.id);
    }

    /// One feed whose first entry got tags "news" and "rust" from `source`:
    /// keywords (new words) stay suggestions, categories are applied.
    fn app_with_suggestions_from(source: TagSource) -> (App, Feed, i64) {
        let (mut app, feed) = app_with_feed();
        let id = app.entries[0].id;
        let s = |tag: &str| crate::model::Suggestion {
            tag: tag.into(),
            source,
            accept: false,
        };
        app.db
            .suggest_tags(
                feed.id,
                &[(app.entries[0].guid.as_str(), vec![s("rust"), s("news")])],
            )
            .unwrap();
        app.reload().unwrap();
        (app, feed, id)
    }

    fn app_with_suggestions() -> (App, Feed, i64) {
        app_with_suggestions_from(TagSource::Keyword)
    }

    fn app_with_auto_tags() -> (App, Feed, i64) {
        app_with_suggestions_from(TagSource::Category)
    }

    #[test]
    fn tags_panel_accept_reject_add() {
        let (mut app, _, id) = app_with_suggestions();
        assert_eq!(app.entries[0].suggested, vec!["news", "rust"]);
        app.handle_key(key('t'));
        assert!(matches!(app.mode, Mode::EntryTags { .. }));
        let rows = app.panel_rows(id).unwrap();
        assert_eq!(
            rows[0],
            PanelRow::Suggested("news".into(), TagSource::Keyword)
        );

        app.handle_key(key('j'));
        app.handle_key(key('y')); // accept rust
        app.handle_key(key('k'));
        app.handle_key(key('n')); // reject news
        let e = app.db.entry(id).unwrap().unwrap();
        assert_eq!(
            (e.tags.clone(), e.suggested.clone()),
            (vec!["rust".to_string()], vec![])
        );

        // Add one by typing.
        app.handle_key(key('a'));
        type_str(&mut app, "#async");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(app.mode, Mode::EntryTags { .. }),
            "back in the panel"
        );
        assert_eq!(
            app.db.entry(id).unwrap().unwrap().tags,
            vec!["async", "rust"]
        );

        // Removing an accepted tag rejects it.
        app.handle_key(key('g'));
        app.handle_key(key('d'));
        assert_eq!(app.db.entry(id).unwrap().unwrap().tags, vec!["rust"]);
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.entries[0].tags, vec!["rust"], "list reloaded");
    }

    #[test]
    fn auto_tags_apply_and_can_be_kept_or_removed() {
        let (mut app, _, id) = app_with_auto_tags();
        assert_eq!(app.entries[0].tags, vec!["news", "rust"], "applied");
        assert!(app.entries[0].suggested.is_empty());
        app.handle_key(key('t'));
        assert_eq!(
            app.panel_rows(id).unwrap(),
            vec![
                PanelRow::Auto("news".into(), TagSource::Category),
                PanelRow::Auto("rust".into(), TagSource::Category),
            ]
        );
        app.handle_key(key('y')); // keep news
        app.handle_key(key('j'));
        app.handle_key(key('n')); // remove rust
        assert_eq!(
            app.panel_rows(id).unwrap(),
            vec![PanelRow::Tag("news".into(), TagSource::Category)]
        );
        assert_eq!(app.db.entry(id).unwrap().unwrap().tags, vec!["news"]);
    }

    #[test]
    fn accepted_entry_tags_show_up_as_tags() {
        let (mut app, _, id) = app_with_suggestions();
        app.handle_key(key('t'));
        app.handle_key(key('A'));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(
            app.db.entry(id).unwrap().unwrap().tags,
            vec!["news", "rust"]
        );

        // Tags only used on entries are left out of the feed list...
        app.handle_key(key('2'));
        assert!(
            !app.rows.iter().any(|r| matches!(r, FeedRow::Tag { .. })),
            "{:?}",
            app.rows
        );
        // ...and listed on the Tags tab, where they open.
        app.handle_key(key('4'));
        let tags: Vec<_> = app
            .tags
            .iter()
            .map(|t| format!("{} {}", t.summary.name, t.summary.total))
            .collect();
        assert_eq!(tags, vec!["news 1", "rust 1"]);
        app.selected = 1;
        app.handle_key(key('l'));
        assert_eq!(
            app.view(),
            &View::Tag {
                name: "rust".into()
            }
        );
        assert_eq!(
            app.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![id]
        );

        // And the filter matches entry tags.
        app.handle_key(key('1'));
        app.handle_key(key('/'));
        type_str(&mut app, "rus");
        assert_eq!(app.entries.len(), 1);
    }

    #[test]
    fn added_tags_use_aliases_and_implications() {
        let db = Db::open_in_memory().unwrap();
        let mut config = Config::default();
        config
            .tags
            .aliases
            .insert("rust".into(), vec!["rustlang".into()]);
        config
            .tags
            .implies
            .insert("tokio".into(), vec!["rust".into()]);
        let mut app = App::new(db, Registry::default(), config).unwrap();
        let feed = app.db.add_feed("https://example.com/rss", "").unwrap();
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        let id = app.entries[0].id;
        app.handle_key(key('t'));
        for name in ["#RustLang", "tokio"] {
            app.handle_key(key('a'));
            type_str(&mut app, name);
            app.handle_key(KeyEvent::from(KeyCode::Enter));
        }
        assert_eq!(
            app.panel_rows(id).unwrap(),
            vec![
                PanelRow::Tag("rust".into(), TagSource::User),
                PanelRow::Tag("tokio".into(), TagSource::User),
            ],
            "rust was already there, so tokio's implication changes nothing"
        );

        let other = app.entries[1].id;
        app.db
            .set_entry_tag(other, "tokio", TagState::Accepted, TagSource::User)
            .unwrap();
        app.mode = Mode::Normal;
        app.selected = 1;
        app.handle_key(key('t'));
        app.handle_key(key('a'));
        type_str(&mut app, "TOKIO");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            app.panel_rows(other).unwrap(),
            vec![
                PanelRow::Auto("rust".into(), TagSource::Implied),
                PanelRow::Tag("tokio".into(), TagSource::User),
            ]
        );
    }

    #[test]
    fn tags_tab_merges_marked_tags() {
        let (mut app, feed, _) = app_with_auto_tags();
        app.db.set_feed_tags(feed.id, &["Tech".into()]).unwrap();
        app.handle_key(key('4'));
        let names = |app: &App| -> Vec<String> {
            app.tags.iter().map(|t| t.summary.name.clone()).collect()
        };
        assert_eq!(names(&app), vec!["news", "rust", "Tech"]);

        // Mark news and rust, unmark and re-mark rust.
        app.selected = 0;
        app.handle_key(key('c'));
        app.handle_key(key('j'));
        app.handle_key(key('c'));
        app.handle_key(key('c'));
        assert_eq!(app.merging, vec!["news"]);
        app.handle_key(key('c'));
        assert_eq!(app.merging, vec!["news", "rust"]);

        // Enter on a marked tag merges the others into it; Esc cancels.
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(&app.mode, Mode::Confirm { action: Confirmable::MergeTags { sources, target }, .. }
                if sources == &["news"] && target == "rust"),
            "{:?}",
            app.mode
        );
        app.handle_key(key('n'));
        assert_eq!(app.view(), &View::Tags, "Enter didn't open the tag");
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.merging.is_empty());

        // Merge both into Tech.
        app.selected = 0;
        app.handle_key(key('c'));
        app.handle_key(key('j'));
        app.handle_key(key('c'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        app.handle_key(key('y'));
        assert_eq!(names(&app), vec!["Tech"]);
        assert!(app.merging.is_empty());
        assert_eq!(app.status.as_deref(), Some("merged news, rust into Tech"));

        // Marks don't survive leaving the tab, and do nothing elsewhere.
        app.handle_key(key('c'));
        app.handle_key(key('1'));
        assert!(app.merging.is_empty());
        app.handle_key(key('c'));
        assert!(app.merging.is_empty());
    }

    #[test]
    fn tags_tab_mutes_sorts_and_renames() {
        let (mut app, feed, id) = app_with_auto_tags();
        app.db.set_feed_tags(feed.id, &["Tech".into()]).unwrap();
        app.handle_key(key('4'));
        let names = |app: &App| -> Vec<String> {
            app.tags.iter().map(|t| t.summary.name.clone()).collect()
        };
        assert_eq!(names(&app), vec!["news", "rust", "Tech"]);

        // Sort by count: Tech covers every entry of the feed.
        app.handle_key(key('S'));
        assert_eq!(app.tag_sort, TagSort::Count);
        assert_eq!(names(&app)[0], "Tech");
        app.handle_key(key('S'));
        app.handle_key(key('S'));
        assert_eq!(app.tag_sort, TagSort::Name);

        // Muting turns the automatic tag back into a suggestion.
        app.selected = 0;
        app.handle_key(key('i'));
        assert!(app.tags[0].muted, "{:?}", app.tags[0]);
        let e = app.db.entry(id).unwrap().unwrap();
        assert_eq!(
            (e.tags, e.suggested),
            (vec!["rust".into()], vec!["news".into()])
        );
        assert_eq!(app.tags[0].summary.name, "news", "still listed");
        app.handle_key(key('i'));
        assert!(!app.tags[0].muted);
        // Unmuting doesn't bring back what muting turned into suggestions,
        // so news (now only a suggestion) leaves the list.
        app.reload().unwrap();
        assert_eq!(names(&app), vec!["rust", "Tech"]);

        // Renaming works from here too, and the cursor follows.
        app.selected = 0;
        app.handle_key(key('e'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_str(&mut app, "zig");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(names(&app), vec!["Tech", "zig"]);
        assert_eq!(app.selected, 1);

        // Filter by name; N finds tags with unread entries.
        app.handle_key(key('/'));
        type_str(&mut app, "te");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(names(&app), vec!["Tech"]);
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        app.selected = 0;
        app.handle_key(key('N'));
        assert_eq!(app.selected, 1, "zig has an unread entry");

        // Mute and sort do nothing elsewhere.
        app.handle_key(key('1'));
        app.handle_key(key('i'));
        app.handle_key(key('S'));
        assert_eq!(app.tag_sort, TagSort::Name);
    }

    #[test]
    fn results_update_the_view_once_per_batch() {
        let (mut app, feed) = app_with_feed();
        let other = app.db.add_feed("https://other.example/rss", "").unwrap();
        let before = app.entries.len();
        app.store_fetch(&other, fetched(&other, SAMPLE_RSS))
            .unwrap();
        app.store_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        assert_eq!(app.entries.len(), before, "stored, not shown yet");
        app.refresh_view().unwrap();
        assert_eq!(app.entries.len(), before * 2);
        assert!(!app.stale, "and only once");
    }

    #[test]
    fn filtering_narrows_what_was_loaded() {
        let (mut app, _feed) = app_with_feed();
        app.handle_key(key('/'));
        type_str(&mut app, "first");
        assert_eq!(app.entries.len(), 1);
        // Something stored meanwhile shows up on the next load, not while
        // typing.
        let other = app.db.add_feed("https://other.example/rss", "").unwrap();
        app.store_fetch(&other, fetched(&other, SAMPLE_RSS))
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(app.entries.len(), 1);
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        app.refresh_view().unwrap();
        assert_eq!(app.entries.len(), 2, "both feeds' first posts");
        app.handle_key(key('h'));
        assert_eq!(app.entries.len(), 4, "filter cleared");
    }

    #[test]
    fn rejected_suggestions_stay_rejected_after_refresh() {
        let (mut app, feed, id) = app_with_suggestions();
        app.handle_key(key('t'));
        app.handle_key(key('n'));
        app.handle_key(key('n'));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        let with_cats = SAMPLE_RSS.replace(
            "<guid>post-1</guid>",
            "<guid>post-1</guid><category>rust</category><category>news</category>",
        );
        app.apply_fetch(&feed, fetched(&feed, with_cats)).unwrap();
        let e = app.db.entry(id).unwrap().unwrap();
        assert!(e.suggested.is_empty() && e.tags.is_empty());
    }

    #[test]
    fn auto_refresh_is_quiet_unless_something_happened() {
        let (mut app, feed) = app_with_feed();
        let not_modified = || {
            Ok(crate::feed::Response {
                status: crate::feed::Status::NotModified,
                url: feed.url.clone(),
                permanent: true,
            })
        };
        app.status = Some("hello".into());
        app.apply_fetch(&feed, not_modified()).unwrap();
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        assert_eq!(
            app.status.as_deref(),
            Some("hello"),
            "nothing new: status untouched"
        );

        let newer = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>n</guid><title>N</title></item></channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, newer)).unwrap();
        assert_eq!(app.status.as_deref(), Some("Sample Feed: 1 new"));

        app.apply_fetch(&feed, Err(anyhow::anyhow!("boom")))
            .unwrap();
        assert!(
            app.status.as_deref().unwrap().contains("boom"),
            "errors are shown"
        );

        // Asked for by the user: "no changes" is reported.
        app.handle_key(key('R'));
        app.start_refreshes();
        app.apply_fetch(&feed, not_modified()).unwrap();
        assert_eq!(app.status.as_deref(), Some("Sample Feed: no changes"));
        // ...but only for that request.
        app.status = None;
        app.apply_fetch(&feed, not_modified()).unwrap();
        assert_eq!(app.status, None);
    }

    #[test]
    fn refresh_on_start_skips_recently_fetched() {
        let (mut app, _) = app_with_feed();
        let never = app.db.add_feed("https://never.example/rss", "").unwrap();
        app.queue_startup(Utc::now()).unwrap();
        assert!(app.refresh_queue.is_empty(), "off by default");
        app.config.general.refresh_on_start = true;
        app.queue_startup(Utc::now()).unwrap();
        let ids: Vec<_> = app.start_refreshes().iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![never.id], "the feed fetched just now is skipped");
    }

    #[test]
    fn cursor_follows_entry_across_refresh() {
        let (mut app, feed) = app_with_feed();
        app.handle_key(key('j'));
        let chosen = app.entries[1].id;
        // A refresh brings in a newer entry that sorts above the cursor.
        let newer = "<rss version=\"2.0\"><channel><title>t</title><item><guid>new</guid>\
            <title>Newest</title><pubDate>Mon, 02 Nov 2099 10:00:00 GMT</pubDate></item>\
            </channel></rss>";
        app.apply_fetch(&feed, fetched(&feed, newer)).unwrap();
        assert_eq!(app.entries.len(), 3);
        assert_eq!(app.entries[app.selected].id, chosen);
    }

    #[test]
    fn deleting_during_refresh_is_silent() {
        let (mut app, feed) = app_with_feed();
        app.db.delete_feed(feed.id).unwrap();
        app.status = None;
        app.apply_fetch(&feed, fetched(&feed, SAMPLE_RSS)).unwrap();
        assert_eq!(app.status, None);
    }

    #[test]
    fn ctrl_c_quits_from_form() {
        let mut app = app();
        app.handle_key(key('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn form_stays_open_on_error() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('a'));
        type_str(&mut app, "https://example.com/rss");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Form(_)));
        assert!(app.status.as_deref().unwrap().starts_with("error"));
    }

    #[test]
    fn open_link_request() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('o'));
        assert!(app.open_request.is_some());
    }

    #[test]
    fn mixed_lists_act_on_what_they_show() {
        let (mut app, feed) = app_with_feed();
        let other = app
            .db
            .add_feed("https://other.example/rss", "Other")
            .unwrap();
        let xml = "<rss version=\"2.0\"><channel><title>o</title>\
                   <item><guid>o1</guid><title>other one</title></item></channel></rss>";
        app.apply_fetch(&other, fetched(&other, xml)).unwrap();
        assert_eq!(app.entries.len(), 3);
        // Narrow the inbox to one of the first feed's entries.
        let title = app
            .entries
            .iter()
            .find(|e| e.feed_id == feed.id)
            .unwrap()
            .title
            .clone();
        app.handle_key(key('/'));
        type_str(&mut app, &title);
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.entries.len(), 1);
        app.handle_key(key('M'));
        assert_eq!(
            app.stats.unread, 2,
            "only the entry shown, not its whole feed"
        );
        assert!(app.entries[0].read);

        // Refresh means all feeds here, not the selected entry's.
        app.handle_key(key('r'));
        assert_eq!(app.refresh_queue.len(), 2);
        app.refresh_queue.clear();
        // Deleting and editing feeds happen in the feed list.
        app.handle_key(key('d'));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.status.as_deref().unwrap().contains("feed list"));
        app.handle_key(key('e'));
        assert_eq!(app.mode, Mode::Normal);

        // A feed's own entries (and the reader on one) still mean that feed.
        app.handle_key(key('2'));
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, FeedRow::Feed(s, _) if s.feed.id == feed.id))
            .unwrap();
        app.selected = i;
        app.handle_key(key('l'));
        app.handle_key(key('l'));
        app.handle_key(key('r'));
        assert_eq!(app.refresh_queue.len(), 1);
        assert_eq!(app.refresh_queue[0].id, feed.id);
    }

    #[test]
    fn refreshing_a_tag_without_feeds_says_so() {
        let (mut app, _, id) = app_with_suggestions();
        app.db
            .set_entry_tag(id, "loose", TagState::Accepted, TagSource::User)
            .unwrap();
        app.handle_key(key('4'));
        app.selected = app
            .tags
            .iter()
            .position(|t| t.summary.name == "loose")
            .unwrap();
        app.handle_key(key('r'));
        assert!(app.refresh_queue.is_empty());
        assert_eq!(app.status.as_deref(), Some("no feed has the tag loose"));
    }

    #[test]
    fn fold_all_expands_even_with_other_tags_collapsed() {
        let (mut app, _, [a, _]) = app_with_tags();
        // A collapsed tag that no feed has any more, kept by an entry.
        app.db
            .set_feed_tags(a.id, &["Tech".into(), "Old".into()])
            .unwrap();
        app.db.set_collapsed("Old", true).unwrap();
        let entry = app.db.entries_for_feed(a.id).unwrap()[0].id;
        app.db
            .set_entry_tag(entry, "Old", TagState::Accepted, TagSource::User)
            .unwrap();
        app.db.set_feed_tags(a.id, &["Tech".into()]).unwrap();
        assert!(app.db.collapsed_tags().unwrap().contains("Old"));
        app.reload().unwrap();
        app.handle_key(key('Z'));
        assert!(app.rows.iter().all(|r| !matches!(
            r,
            FeedRow::Tag {
                collapsed: false,
                ..
            }
        )));
        app.handle_key(key('Z'));
        assert!(
            app.rows.iter().all(|r| !matches!(
                r,
                FeedRow::Tag {
                    collapsed: true,
                    ..
                }
            )),
            "the second press expands"
        );
    }

    #[test]
    fn deleting_a_feed_keeps_the_cursor_in_place() {
        let (mut app, _, [a, b]) = app_with_tags();
        let at = |app: &App, id| {
            app.rows
                .iter()
                .position(|r| matches!(r, FeedRow::Feed(s, _) if s.feed.id == id))
        };
        let i = at(&app, a.id).unwrap();
        app.selected = i;
        // From the feed's entries, too.
        app.handle_key(key('l'));
        app.handle_key(key('d'));
        app.handle_key(key('y'));
        assert_eq!(app.view(), &View::Feeds);
        assert_eq!(at(&app, a.id), None);
        assert_eq!(app.selected, i);
        assert_eq!(at(&app, b.id), Some(i), "on the feed that took its place");
    }

    #[test]
    fn tags_panel_keeps_its_cursor() {
        let (mut app, _, _) = app_with_suggestions();
        app.handle_key(key('t'));
        // Down to the last row ("rust"), reject it: the cursor stays on the
        // last row left.
        app.handle_key(key('j'));
        app.handle_key(key('n'));
        assert_eq!(
            app.mode,
            Mode::EntryTags {
                entry_id: app.entries[0].id,
                selected: 0
            }
        );
        // Adding returns to the new tag; cancelling to where it was.
        app.handle_key(key('a'));
        type_str(&mut app, "zebra");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        let Mode::EntryTags { entry_id, selected } = app.mode.clone() else {
            panic!("{:?}", app.mode);
        };
        assert_eq!(app.panel_rows(entry_id).unwrap()[selected].tag(), "zebra");
        app.handle_key(key('a'));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.mode, Mode::EntryTags { entry_id, selected });
        // The configured back key closes it.
        app.handle_key(key('h'));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn feed_form_and_rename_use_aliases() {
        let db = Db::open_in_memory().unwrap();
        let mut config = Config::default();
        config
            .tags
            .aliases
            .insert("rust".into(), vec!["rustlang".into()]);
        let mut app = App::new(db, Registry::default(), config).unwrap();
        app.handle_key(key('2'));
        app.handle_key(key('a'));
        type_str(&mut app, "https://example.com/rss");
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        app.handle_key(KeyEvent::from(KeyCode::Tab));
        type_str(&mut app, "rustlang, Rust, tech");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        let feed = &app.db.feeds().unwrap()[0];
        assert_eq!(feed.tags, vec!["rust", "tech"]);

        app.selected = app
            .rows
            .iter()
            .position(|r| matches!(r, FeedRow::Tag { name, .. } if name == "tech"))
            .unwrap();
        app.handle_key(key('e'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_str(&mut app, "RustLang");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.db.feeds().unwrap()[0].tags, vec!["rust"]);
    }

    #[test]
    fn help_scrolls_and_closes() {
        let mut app = app();
        app.handle_key(key('?'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        assert_eq!(app.mode, Mode::Help { scroll: 2 });
        app.handle_key(key('k'));
        assert_eq!(app.mode, Mode::Help { scroll: 1 });
        app.handle_key(key('x'));
        assert_eq!(app.mode, Mode::Normal);
    }
}
