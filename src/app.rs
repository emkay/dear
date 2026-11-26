//! Application state and key handling, independent of the terminal so it can
//! be unit tested.

use std::collections::HashSet;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::config::Config;
use crate::db::Db;
use crate::feed::ParsedFeed;
use crate::model::{Entry, Feed, FeedSummary, Stats};
use crate::plugin::Registry;
use crate::refresh;

#[derive(Debug, Clone, PartialEq)]
pub enum View {
    /// Unread entries across all feeds.
    Dashboard,
    /// List of subscribed feeds.
    Feeds,
    /// Starred entries from all feeds.
    Starred,
    /// Entries of one feed.
    Entries { feed_id: i64 },
    /// A single entry.
    Reader { entry_id: i64 },
    /// Entries from all feeds matching a search.
    Search { query: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum Field {
    Url,
    Title,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeedForm {
    /// `None` when adding, `Some(id)` when editing.
    pub editing: Option<i64>,
    pub url: String,
    pub title: String,
    pub focus: Field,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    Form(FeedForm),
    ConfirmDelete {
        feed_id: i64,
        title: String,
    },
    Help,
    /// Editing `App::filter`; the list narrows as you type.
    Filter,
    /// Typing a query for a search across all entries.
    Search(String),
}

/// Keyboard actions, decoupled from the physical keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Up,
    Down,
    Top,
    Bottom,
    PageUp,
    PageDown,
    Open,
    /// Next / previous entry from the reader; plain down / up in lists.
    NextEntry,
    PrevEntry,
    Back,
    Quit,
    NextTab,
    GoDashboard,
    GoFeeds,
    GoStarred,
    Add,
    Edit,
    Delete,
    Refresh,
    RefreshAll,
    ToggleRead,
    ToggleStar,
    MarkAllRead,
    OpenLink,
    Filter,
    Search,
    Help,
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

/// Case-insensitive substring match against any of `fields`.
/// `query` must already be lowercase.
fn matches(query: &str, fields: &[&str]) -> bool {
    fields.iter().any(|f| f.to_lowercase().contains(query))
}

/// Vim-style bindings; arrow keys and friends work too.
pub fn action_for(key: KeyEvent) -> Option<Action> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    Some(match key.code {
        KeyCode::Char('c') if ctrl => Action::Quit,
        KeyCode::Char('d') if ctrl => Action::PageDown,
        KeyCode::Char('u') if ctrl => Action::PageUp,
        KeyCode::Char('f') if ctrl => Action::PageDown,
        KeyCode::Char('b') if ctrl => Action::PageUp,
        KeyCode::Char('j') | KeyCode::Down => Action::Down,
        KeyCode::Char('k') | KeyCode::Up => Action::Up,
        KeyCode::Char('g') | KeyCode::Home => Action::Top,
        KeyCode::Char('G') | KeyCode::End => Action::Bottom,
        KeyCode::PageDown | KeyCode::Char(' ') => Action::PageDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => Action::Open,
        KeyCode::Char('J' | 'n') => Action::NextEntry,
        KeyCode::Char('K' | 'p') => Action::PrevEntry,
        KeyCode::Char('h') | KeyCode::Left | KeyCode::Esc | KeyCode::Backspace => Action::Back,
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Tab => Action::NextTab,
        KeyCode::Char('1') => Action::GoDashboard,
        KeyCode::Char('2') => Action::GoFeeds,
        KeyCode::Char('3') => Action::GoStarred,
        KeyCode::Char('a') => Action::Add,
        KeyCode::Char('e') => Action::Edit,
        KeyCode::Char('d') => Action::Delete,
        KeyCode::Char('r') => Action::Refresh,
        KeyCode::Char('R') => Action::RefreshAll,
        KeyCode::Char('m') => Action::ToggleRead,
        KeyCode::Char('f') => Action::ToggleStar,
        KeyCode::Char('M') => Action::MarkAllRead,
        KeyCode::Char('o') => Action::OpenLink,
        KeyCode::Char('/') => Action::Filter,
        KeyCode::Char('s') => Action::Search,
        KeyCode::Char('?') => Action::Help,
        _ => return None,
    })
}

/// The entry open in the reader, with its rendered body.
pub struct Reader {
    pub entry: Entry,
    pub text: String,
}

pub struct App {
    pub db: Db,
    pub plugins: Registry,
    pub config: Config,
    /// Navigation stack; the last element is the current view.
    pub stack: Vec<View>,
    pub mode: Mode,
    pub selected: usize,
    /// Narrows the current list; empty means no filter. Cleared when moving
    /// to a different list, kept while reading.
    pub filter: String,
    pub feeds: Vec<FeedSummary>,
    pub entries: Vec<Entry>,
    pub stats: Stats,
    pub reader: Option<Reader>,
    /// Reader scroll offset; clamped by the UI.
    pub scroll: u16,
    pub status: Option<String>,
    pub should_quit: bool,
    /// Feeds the runner should fetch. Drained by the event loop.
    pub refresh_queue: Vec<Feed>,
    /// Ids of feeds currently being fetched.
    pub in_flight: HashSet<i64>,
    /// Link the runner should open in a browser.
    pub open_request: Option<String>,
    /// Rows visible in the list area (updated by the UI) for paging.
    pub page_size: usize,
}

impl App {
    pub fn new(db: Db, plugins: Registry, config: Config) -> Result<Self> {
        let mut app = Self {
            db,
            plugins,
            config,
            stack: vec![View::Dashboard],
            mode: Mode::Normal,
            selected: 0,
            filter: String::new(),
            feeds: Vec::new(),
            entries: Vec::new(),
            stats: Stats::default(),
            reader: None,
            scroll: 0,
            status: None,
            should_quit: false,
            refresh_queue: Vec::new(),
            in_flight: HashSet::new(),
            open_request: None,
            page_size: 10,
        };
        app.load(None)?;
        Ok(app)
    }

    pub fn view(&self) -> &View {
        self.stack.last().expect("view stack is never empty")
    }

    /// Id of the selected row (feed id in the feed list, entry id otherwise).
    fn selected_id(&self) -> Option<i64> {
        match self.view() {
            View::Feeds => self.feeds.get(self.selected).map(|s| s.feed.id),
            View::Dashboard | View::Starred | View::Entries { .. } | View::Search { .. } => {
                self.entries.get(self.selected).map(|e| e.id)
            }
            View::Reader { .. } => None,
        }
    }

    fn list_len(&self) -> usize {
        match self.view() {
            View::Dashboard | View::Starred | View::Entries { .. } | View::Search { .. } => {
                self.entries.len()
            }
            View::Feeds => self.feeds.len(),
            // The reader steps through the list it was opened from.
            View::Reader { .. } => self.entries.len(),
        }
    }

    /// Reload the current view from the database, keeping the cursor on the
    /// same row even if rows were added or removed around it.
    pub fn reload(&mut self) -> Result<()> {
        let keep = self.selected_id();
        self.load(keep)
    }

    /// Load the current view from the database and put the cursor on the row
    /// with id `select` if it is present.
    fn load(&mut self, select: Option<i64>) -> Result<()> {
        self.stats = self.db.stats()?;
        self.feeds = self.db.feed_summaries()?;
        match self.view().clone() {
            View::Dashboard => self.entries = self.db.unread_entries()?,
            View::Starred => self.entries = self.db.starred_entries()?,
            View::Feeds => {}
            View::Entries { feed_id } => self.entries = self.db.entries_for_feed(feed_id)?,
            View::Search { query } => self.entries = self.db.search_entries(&query)?,
            View::Reader { entry_id } => {
                self.reader = self.db.entry(entry_id)?.map(|entry| Reader {
                    text: self.render_entry(&entry),
                    entry,
                });
            }
        }
        let q = self.filter.to_lowercase();
        if !q.is_empty() {
            match self.view() {
                View::Feeds => self
                    .feeds
                    .retain(|s| matches(&q, &[&s.feed.title, &s.feed.url])),
                // The reader keeps the (already filtered) list it came from.
                View::Reader { .. } => {}
                _ => self.entries.retain(|e| {
                    let author = e.author.as_deref().unwrap_or_default();
                    matches(&q, &[&e.title, &e.feed_title, author])
                }),
            }
        }
        let found = select.and_then(|id| match self.view() {
            View::Feeds => self.feeds.iter().position(|s| s.feed.id == id),
            _ => self.entries.iter().position(|e| e.id == id),
        });
        if let Some(i) = found {
            self.selected = i;
        }
        self.selected = self.selected.min(self.list_len().saturating_sub(1));
        Ok(())
    }

    fn render_entry(&self, entry: &Entry) -> String {
        let width = usize::from(self.config.ui.reader_width.max(20));
        let mut body = html2text::from_read(entry.content.as_bytes(), width)
            .unwrap_or_else(|_| entry.content.clone());
        self.plugins.render_entry(entry, &mut body);
        body
    }

    /// The entry under the cursor, or the one open in the reader.
    pub fn current_entry(&self) -> Option<&Entry> {
        match self.view() {
            View::Reader { .. } => self.reader.as_ref().map(|r| &r.entry),
            View::Dashboard | View::Starred | View::Entries { .. } | View::Search { .. } => {
                self.entries.get(self.selected)
            }
            View::Feeds => None,
        }
    }

    /// The feed the user is "on": the selected feed in the feed list, or the
    /// feed of the current entry list / entry.
    fn current_feed(&self) -> Option<Feed> {
        let id = match self.view() {
            View::Feeds => return self.feeds.get(self.selected).map(|s| s.feed.clone()),
            View::Entries { feed_id } => *feed_id,
            View::Dashboard | View::Starred | View::Reader { .. } | View::Search { .. } => {
                self.current_entry()?.feed_id
            }
        };
        self.db.feed(id).ok().flatten()
    }

    fn push(&mut self, view: View) -> Result<()> {
        if !matches!(view, View::Reader { .. }) {
            self.filter.clear();
        }
        self.stack.push(view);
        self.scroll = 0;
        self.load(None)
    }

    fn pop(&mut self) -> Result<()> {
        if self.stack.len() > 1 {
            // Put the cursor back on the item we came from.
            let came_from = match self.stack.pop() {
                Some(View::Reader { entry_id }) => Some(entry_id),
                Some(View::Entries { feed_id }) => {
                    self.filter.clear();
                    Some(feed_id)
                }
                _ => {
                    self.filter.clear();
                    None
                }
            };
            self.reader = None;
            self.load(came_from)?;
        }
        Ok(())
    }

    fn switch_root(&mut self, view: View) -> Result<()> {
        self.stack = vec![view];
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
                if let Some(action) = action_for(key) {
                    self.perform(action)?;
                }
            }
            Mode::Help => {}
            Mode::ConfirmDelete { feed_id, title } => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.db.delete_feed(feed_id)?;
                    // Drop any views referencing the deleted feed.
                    let root = self.stack[0].clone();
                    self.switch_root(root)?;
                    self.status = Some(format!("deleted {title}"));
                }
            }
            Mode::Form(form) => self.form_key(key, form)?,
            Mode::Filter => {
                match key.code {
                    KeyCode::Esc => self.filter.clear(),
                    KeyCode::Enter => {}
                    _ => {
                        edit_line(&mut self.filter, key);
                        self.mode = Mode::Filter;
                    }
                }
                self.reload()?;
            }
            Mode::Search(mut query) => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    let query = query.trim().to_string();
                    if !query.is_empty() {
                        // A new search replaces the current results.
                        if matches!(self.view(), View::Search { .. }) {
                            self.stack.pop();
                        }
                        self.selected = 0;
                        self.push(View::Search { query })?;
                    }
                }
                _ => {
                    edit_line(&mut query, key);
                    self.mode = Mode::Search(query);
                }
            },
        }
        Ok(())
    }

    fn form_key(&mut self, key: KeyEvent, mut form: FeedForm) -> Result<()> {
        let field = match form.focus {
            Field::Url => &mut form.url,
            Field::Title => &mut form.title,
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
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                form.focus = match form.focus {
                    Field::Url => Field::Title,
                    Field::Title => Field::Url,
                }
            }
            _ => edit_line(field, key),
        }
        self.mode = Mode::Form(form);
        Ok(())
    }

    fn submit_form(&mut self, form: &FeedForm) -> Result<()> {
        match form.editing {
            Some(id) => {
                self.db.update_feed(id, &form.url, &form.title)?;
                self.status = Some("feed updated".into());
            }
            None => {
                let feed = self.db.add_feed(&form.url, &form.title)?;
                self.status = Some(format!("added {}", feed.title));
                self.refresh_queue.push(feed);
            }
        }
        self.reload()
    }

    pub fn perform(&mut self, action: Action) -> Result<()> {
        let len = self.list_len();
        let page = self.page_size.max(1);
        let in_reader = matches!(self.view(), View::Reader { .. });
        match action {
            Action::Quit => {
                if self.stack.len() > 1 {
                    self.pop()?;
                } else {
                    self.should_quit = true;
                }
            }
            Action::Back if !in_reader && !self.filter.is_empty() => {
                self.filter.clear();
                self.reload()?;
            }
            Action::Back => self.pop()?,
            Action::Up if in_reader => self.scroll = self.scroll.saturating_sub(1),
            Action::Down if in_reader => self.scroll = self.scroll.saturating_add(1),
            Action::PageUp if in_reader => {
                self.scroll = self.scroll.saturating_sub(page as u16);
            }
            Action::PageDown if in_reader => {
                self.scroll = self.scroll.saturating_add(page as u16);
            }
            Action::Top if in_reader => self.scroll = 0,
            Action::Bottom if in_reader => self.scroll = u16::MAX,
            Action::NextEntry if in_reader => self.step_reader(true)?,
            Action::PrevEntry if in_reader => self.step_reader(false)?,
            Action::Up | Action::PrevEntry => self.selected = self.selected.saturating_sub(1),
            Action::Down | Action::NextEntry => {
                self.selected = (self.selected + 1).min(len.saturating_sub(1));
            }
            Action::Top => self.selected = 0,
            Action::Bottom => self.selected = len.saturating_sub(1),
            Action::PageUp => self.selected = self.selected.saturating_sub(page),
            Action::PageDown => self.selected = (self.selected + page).min(len.saturating_sub(1)),
            Action::Open => self.open()?,
            Action::NextTab => match self.stack[0] {
                View::Dashboard => self.switch_root(View::Feeds)?,
                View::Feeds => self.switch_root(View::Starred)?,
                _ => self.switch_root(View::Dashboard)?,
            },
            Action::GoDashboard => self.switch_root(View::Dashboard)?,
            Action::GoFeeds => self.switch_root(View::Feeds)?,
            Action::GoStarred => self.switch_root(View::Starred)?,
            Action::Add => {
                self.mode = Mode::Form(FeedForm {
                    editing: None,
                    url: String::new(),
                    title: String::new(),
                    focus: Field::Url,
                })
            }
            Action::Edit => {
                if let Some(feed) = self.current_feed() {
                    self.mode = Mode::Form(FeedForm {
                        editing: Some(feed.id),
                        url: feed.url,
                        title: feed.title,
                        focus: Field::Url,
                    });
                }
            }
            Action::Delete => {
                if let Some(feed) = self.current_feed() {
                    self.mode = Mode::ConfirmDelete {
                        feed_id: feed.id,
                        title: feed.title,
                    };
                }
            }
            Action::Refresh => match self.current_feed() {
                Some(feed) => self.refresh_queue.push(feed),
                None => self.refresh_queue.extend(self.db.feeds()?),
            },
            Action::RefreshAll => self.refresh_queue.extend(self.db.feeds()?),
            Action::ToggleRead => {
                if let Some(&Entry { id, read, .. }) = self.current_entry() {
                    self.db.set_read(id, !read)?;
                    self.reload()?;
                    if matches!(self.view(), View::Entries { .. }) {
                        self.perform(Action::Down)?;
                    }
                }
            }
            Action::ToggleStar => {
                if let Some(&Entry { id, starred, .. }) = self.current_entry() {
                    self.db.set_starred(id, !starred)?;
                    self.reload()?;
                }
            }
            Action::MarkAllRead => {
                if let Some(feed) = self.current_feed() {
                    let n = self.db.mark_feed_read(feed.id)?;
                    self.status = Some(format!("marked {n} entries read in {}", feed.title));
                    self.reload()?;
                }
            }
            Action::OpenLink => match self.current_entry().and_then(|e| e.link.clone()) {
                Some(link) => self.open_request = Some(link),
                None => self.status = Some("entry has no link".into()),
            },
            // Filtering or searching from the reader would lose its place
            // in the list it is stepping through.
            Action::Filter | Action::Search if in_reader => {}
            Action::Filter => self.mode = Mode::Filter,
            Action::Search => self.mode = Mode::Search(String::new()),
            Action::Help => self.mode = Mode::Help,
        }
        Ok(())
    }

    fn open(&mut self) -> Result<()> {
        match self.view() {
            View::Feeds => {
                if let Some(s) = self.feeds.get(self.selected) {
                    let feed_id = s.feed.id;
                    self.selected = 0;
                    self.push(View::Entries { feed_id })?;
                }
            }
            View::Dashboard | View::Starred | View::Entries { .. } | View::Search { .. } => {
                // `selected` keeps pointing into the list while reading, so
                // next/previous can step through it.
                if let Some(e) = self.entries.get(self.selected) {
                    let entry_id = e.id;
                    self.db.set_read(entry_id, true)?;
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
        let Some((i, entry_id)) = target.and_then(|i| self.entries.get(i).map(|e| (i, e.id)))
        else {
            self.status = Some(if forward { "last entry" } else { "first entry" }.into());
            return Ok(());
        };
        self.selected = i;
        self.db.set_read(entry_id, true)?;
        self.stack.pop();
        self.push(View::Reader { entry_id })
    }

    /// Queue feeds whose last fetch is older than the configured refresh
    /// interval. Does nothing when auto-refresh is disabled.
    pub fn queue_due(&mut self, now: DateTime<Utc>) -> Result<()> {
        let cutoff = i64::try_from(self.config.general.refresh_interval_mins)
            .ok()
            .filter(|&mins| mins > 0)
            .and_then(TimeDelta::try_minutes)
            .and_then(|interval| now.checked_sub_signed(interval));
        if let Some(cutoff) = cutoff {
            let due = self.db.feeds()?.into_iter();
            self.refresh_queue
                .extend(due.filter(|f| f.last_fetched.is_none_or(|t| t <= cutoff)));
        }
        Ok(())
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
    pub fn apply_fetch(&mut self, feed: &Feed, result: Result<ParsedFeed>) -> Result<()> {
        self.in_flight.remove(&feed.id);
        let outcome = refresh::store(&mut self.db, &self.plugins, feed, result);
        // Use the stored title: it may be user-set or just learned from the feed.
        let title = self
            .db
            .feed(feed.id)?
            .map_or_else(|| feed.title.clone(), |f| f.title);
        match outcome {
            Ok(None) => {}
            Ok(Some(n)) => self.status = Some(format!("{title}: {n} new")),
            Err(e) => self.status = Some(format!("{title}: {e:#}")),
        }
        // Don't reload the reader out from under the user; just update counts.
        if matches!(self.view(), View::Reader { .. }) {
            self.stats = self.db.stats()?;
            self.feeds = self.db.feed_summaries()?;
        } else {
            self.reload()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{SAMPLE_RSS, parse};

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
        app.apply_fetch(&feed, parse(SAMPLE_RSS.as_bytes()))
            .unwrap();
        (app, feed)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(c));
        }
    }

    #[test]
    fn arrows_and_vim_keys_match() {
        assert_eq!(
            action_for(key('j')),
            action_for(KeyEvent::from(KeyCode::Down))
        );
        assert_eq!(
            action_for(key('k')),
            action_for(KeyEvent::from(KeyCode::Up))
        );
        assert_eq!(
            action_for(key('l')),
            action_for(KeyEvent::from(KeyCode::Right))
        );
        assert_eq!(
            action_for(key('h')),
            action_for(KeyEvent::from(KeyCode::Left))
        );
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
        assert_eq!(app.entries.len(), 1);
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
    fn dashboard_cursor_stays_after_reading() {
        let (mut app, feed) = app_with_feed();
        let more = "<rss version=\"2.0\"><channel><title>t</title>\
            <item><guid>c</guid><title>C</title></item></channel></rss>";
        app.apply_fetch(&feed, parse(more.as_bytes())).unwrap();
        assert_eq!(app.entries.len(), 3);
        app.handle_key(key('j'));
        let next = app.entries[2].id;
        // Reading entry 1 removes it from the unread list; the cursor should
        // land on the entry that followed it, not jump to the top.
        app.handle_key(key('l'));
        app.handle_key(key('h'));
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.entries[app.selected].id, next);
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
        assert_eq!(app.mode, Mode::Filter);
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
        assert_eq!(app.feeds.len(), 1, "feeds match by URL");
        type_str(&mut app, "x");
        assert!(app.feeds.is_empty());
    }

    #[test]
    fn search_all_entries() {
        let (mut app, _) = app_with_feed();
        app.handle_key(key('M'));
        assert!(app.entries.is_empty(), "everything read");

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
        assert_eq!(
            app.view(),
            &View::Dashboard,
            "Tab cycles back to the dashboard"
        );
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
        app.apply_fetch(&feed, parse(SAMPLE_RSS.as_bytes()))
            .unwrap();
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
    fn fetch_error_recorded() {
        let (mut app, feed) = app_with_feed();
        app.apply_fetch(&feed, Err(anyhow::anyhow!("boom")))
            .unwrap();
        let f = app.db.feed(feed.id).unwrap().unwrap();
        assert_eq!(f.last_error.as_deref(), Some("boom"));
        assert_eq!(f.title, "Sample Feed", "title learned from first fetch");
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
        app.apply_fetch(&feed, parse(newer.as_bytes())).unwrap();
        assert_eq!(app.entries.len(), 3);
        assert_eq!(app.entries[app.selected].id, chosen);
    }

    #[test]
    fn deleting_during_refresh_is_silent() {
        let (mut app, feed) = app_with_feed();
        app.db.delete_feed(feed.id).unwrap();
        app.status = None;
        app.apply_fetch(&feed, parse(SAMPLE_RSS.as_bytes()))
            .unwrap();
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
}
