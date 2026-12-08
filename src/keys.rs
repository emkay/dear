//! Keyboard actions and configurable key bindings.
//!
//! Bindings come from built-in defaults, overridden per action by the
//! `[keys]` table in the config:
//!
//! ```toml
//! [keys]
//! down = ["j", "Down", "Ctrl-n"]   # replaces the defaults for `down`
//! open-link = []                   # unbinds it
//! ```
//!
//! A key given in the config is removed from whatever action had it by
//! default. Ctrl-C always quits, and keys inside prompts and forms (Enter,
//! Esc, Tab, ...) are fixed.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use anyhow::{Result, anyhow, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Keyboard actions, decoupled from the physical keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// Next unread entry (from the reader or a list), or next feed / tag
    /// with unread entries in the feed list.
    NextUnread,
    Back,
    Quit,
    NextTab,
    GoDashboard,
    GoFeeds,
    GoStarred,
    GoTags,
    Add,
    Edit,
    Delete,
    Refresh,
    RefreshAll,
    ToggleRead,
    ToggleStar,
    /// Review the entry's tags and suggestions.
    EditTags,
    /// Archive / un-archive the entry, or archive every entry in the list.
    ToggleArchive,
    ArchiveAll,
    /// Collapse / expand the tag under the cursor, or every tag.
    ToggleFold,
    ToggleFoldAll,
    /// On the Tags tab: mute / unmute the tag (never apply it
    /// automatically), and change the sort order.
    ToggleMute,
    CycleSort,
    /// On the Tags tab: mark / unmark the tag to merge into another.
    MergeTag,
    MarkAllRead,
    OpenLink,
    Filter,
    Search,
    Help,
}

impl Action {
    /// Every action, in the order shown in documentation.
    pub const ALL: [Action; 37] = [
        Action::Up,
        Action::Down,
        Action::Top,
        Action::Bottom,
        Action::PageUp,
        Action::PageDown,
        Action::Open,
        Action::NextEntry,
        Action::PrevEntry,
        Action::NextUnread,
        Action::Back,
        Action::Quit,
        Action::NextTab,
        Action::GoDashboard,
        Action::GoFeeds,
        Action::GoStarred,
        Action::GoTags,
        Action::Add,
        Action::Edit,
        Action::Delete,
        Action::Refresh,
        Action::RefreshAll,
        Action::ToggleRead,
        Action::ToggleStar,
        Action::EditTags,
        Action::ToggleArchive,
        Action::ArchiveAll,
        Action::ToggleFold,
        Action::ToggleFoldAll,
        Action::ToggleMute,
        Action::CycleSort,
        Action::MergeTag,
        Action::MarkAllRead,
        Action::OpenLink,
        Action::Filter,
        Action::Search,
        Action::Help,
    ];

    /// Config name and default keys.
    fn spec(self) -> (&'static str, &'static [&'static str]) {
        use Action::*;
        match self {
            Up => ("up", &["k", "Up"]),
            Down => ("down", &["j", "Down"]),
            Top => ("top", &["g", "Home"]),
            Bottom => ("bottom", &["G", "End"]),
            PageUp => ("page-up", &["Ctrl-u", "Ctrl-b", "PageUp"]),
            PageDown => ("page-down", &["Ctrl-d", "Ctrl-f", "PageDown", "Space"]),
            Open => ("open", &["l", "Right", "Enter"]),
            NextEntry => ("next-entry", &["J", "n"]),
            PrevEntry => ("prev-entry", &["K", "p"]),
            NextUnread => ("next-unread", &["N"]),
            Back => ("back", &["h", "Left", "Esc", "Backspace"]),
            Quit => ("quit", &["q"]),
            NextTab => ("next-tab", &["Tab"]),
            GoDashboard => ("go-dashboard", &["1"]),
            GoFeeds => ("go-feeds", &["2"]),
            GoStarred => ("go-starred", &["3"]),
            GoTags => ("go-tags", &["4"]),
            Add => ("add", &["a"]),
            Edit => ("edit", &["e"]),
            Delete => ("delete", &["d"]),
            Refresh => ("refresh", &["r"]),
            RefreshAll => ("refresh-all", &["R"]),
            ToggleRead => ("toggle-read", &["m"]),
            ToggleStar => ("toggle-star", &["f"]),
            EditTags => ("tags", &["t"]),
            ToggleArchive => ("toggle-archive", &["x"]),
            ArchiveAll => ("archive-all", &["X"]),
            ToggleFold => ("toggle-fold", &["z"]),
            ToggleFoldAll => ("toggle-fold-all", &["Z"]),
            ToggleMute => ("toggle-mute", &["i"]),
            CycleSort => ("sort", &["S"]),
            MergeTag => ("merge-tag", &["c"]),
            MarkAllRead => ("mark-all-read", &["M"]),
            OpenLink => ("open-link", &["o"]),
            Filter => ("filter", &["/"]),
            Search => ("search", &["s"]),
            Help => ("help", &["?"]),
        }
    }

    /// Name used in the `[keys]` config table.
    pub fn name(self) -> &'static str {
        self.spec().0
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }
}

/// A key plus Ctrl / Alt. Shift is not tracked separately: it is part of the
/// character (`G` vs `g`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    code: KeyCode,
    mods: KeyModifiers,
}

impl Key {
    fn new(code: KeyCode, mods: KeyModifiers) -> Self {
        let mods = mods & (KeyModifiers::CONTROL | KeyModifiers::ALT);
        // Terminals report Ctrl-D and Ctrl-d the same way.
        let code = match code {
            KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL) => {
                KeyCode::Char(c.to_ascii_lowercase())
            }
            other => other,
        };
        Self { code, mods }
    }

    /// Parse `j`, `G`, `/`, `Enter`, `PageDown`, `Space`, `F5`, `Ctrl-d`,
    /// `Alt-x`. Names and modifiers are case-insensitive.
    pub fn parse(s: &str) -> Result<Self> {
        let mut mods = KeyModifiers::NONE;
        let mut rest = s;
        // Only treat "X-" as a modifier if something follows it, so "-" and
        // "Ctrl--" parse.
        while let Some((prefix, tail)) = rest.split_once('-').filter(|(_, t)| !t.is_empty()) {
            match prefix.to_ascii_lowercase().as_str() {
                "ctrl" | "c" => mods |= KeyModifiers::CONTROL,
                "alt" | "a" | "m" | "meta" => mods |= KeyModifiers::ALT,
                _ => break,
            }
            rest = tail;
        }
        let mut chars = rest.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(c), None) => KeyCode::Char(c),
            _ => match rest.to_ascii_lowercase().as_str() {
                "enter" | "return" => KeyCode::Enter,
                "esc" | "escape" => KeyCode::Esc,
                "tab" => KeyCode::Tab,
                "backtab" => KeyCode::BackTab,
                "backspace" => KeyCode::Backspace,
                "delete" | "del" => KeyCode::Delete,
                "insert" | "ins" => KeyCode::Insert,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pageup" | "pgup" => KeyCode::PageUp,
                "pagedown" | "pgdn" => KeyCode::PageDown,
                "space" => KeyCode::Char(' '),
                f if f.starts_with('f') => match f[1..].parse::<u8>() {
                    Ok(n @ 1..=24) => KeyCode::F(n),
                    _ => bail!("unknown key {s:?}"),
                },
                _ => bail!("unknown key {s:?}"),
            },
        };
        Ok(Self::new(code, mods))
    }

    pub fn from_event(e: KeyEvent) -> Self {
        Self::new(e.code, e.modifiers)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mods.contains(KeyModifiers::CONTROL) {
            f.write_str("Ctrl-")?;
        }
        if self.mods.contains(KeyModifiers::ALT) {
            f.write_str("Alt-")?;
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::F(n) => write!(f, "F{n}"),
            KeyCode::Enter => f.write_str("Enter"),
            KeyCode::Esc => f.write_str("Esc"),
            KeyCode::Tab => f.write_str("Tab"),
            KeyCode::BackTab => f.write_str("BackTab"),
            KeyCode::Backspace => f.write_str("Backspace"),
            KeyCode::Delete => f.write_str("Delete"),
            KeyCode::Insert => f.write_str("Insert"),
            KeyCode::Up => f.write_str("Up"),
            KeyCode::Down => f.write_str("Down"),
            KeyCode::Left => f.write_str("Left"),
            KeyCode::Right => f.write_str("Right"),
            KeyCode::Home => f.write_str("Home"),
            KeyCode::End => f.write_str("End"),
            KeyCode::PageUp => f.write_str("PageUp"),
            KeyCode::PageDown => f.write_str("PageDown"),
            other => write!(f, "{other:?}"),
        }
    }
}

pub struct Keymap {
    lookup: HashMap<Key, Action>,
    keys: HashMap<Action, Vec<Key>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(&BTreeMap::new()).expect("default bindings are valid")
    }
}

impl Keymap {
    /// Build from the defaults plus `overrides` (action name -> keys).
    pub fn new(overrides: &BTreeMap<String, Vec<String>>) -> Result<Self> {
        let mut keys: HashMap<Action, Vec<Key>> = HashMap::new();
        for action in Action::ALL {
            let defaults = action.spec().1.iter().map(|k| Key::parse(k));
            keys.insert(action, defaults.collect::<Result<_>>()?);
        }

        // Keys the user assigned, and to which action.
        let mut claimed: HashMap<Key, Action> = HashMap::new();
        for (name, list) in overrides {
            let action = Action::from_name(name).ok_or_else(|| {
                anyhow!("keys.{name}: unknown action (see `dear keys` for the list)")
            })?;
            let parsed = list
                .iter()
                .map(|k| Key::parse(k).map_err(|e| anyhow!("keys.{name}: {e}")))
                .collect::<Result<Vec<_>>>()?;
            for &key in &parsed {
                if key == Key::new(KeyCode::Char('c'), KeyModifiers::CONTROL) {
                    bail!("keys.{name}: Ctrl-c always quits and can't be bound");
                }
                if let Some(other) = claimed.insert(key, action)
                    && other != action
                {
                    bail!("key {key} is bound to both {} and {name}", other.name());
                }
            }
            keys.insert(action, parsed);
        }
        // Assigned keys stop working for whatever had them by default.
        for (action, list) in &mut keys {
            list.retain(|k| claimed.get(k).is_none_or(|owner| owner == action));
        }

        let mut lookup = HashMap::new();
        for action in Action::ALL {
            for &key in &keys[&action] {
                lookup.insert(key, action);
            }
        }
        Ok(Self { lookup, keys })
    }

    pub fn action(&self, event: KeyEvent) -> Option<Action> {
        self.lookup.get(&Key::from_event(event)).copied()
    }

    pub fn keys(&self, action: Action) -> &[Key] {
        &self.keys[&action]
    }

    /// The first key bound to `action`, for hints.
    pub fn hint(&self, action: Action) -> Option<String> {
        self.keys(action).first().map(Key::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn map(pairs: &[(&str, &[&str])]) -> Result<Keymap> {
        let overrides = pairs
            .iter()
            .map(|(a, ks)| (a.to_string(), ks.iter().map(|k| k.to_string()).collect()))
            .collect();
        Keymap::new(&overrides)
    }

    #[test]
    fn parse_and_display() {
        for (input, shown) in [
            ("j", "j"),
            ("G", "G"),
            ("/", "/"),
            ("-", "-"),
            ("Ctrl--", "Ctrl--"),
            ("space", "Space"),
            ("PGDN", "PageDown"),
            ("ctrl-D", "Ctrl-d"),
            ("C-x", "Ctrl-x"),
            ("Alt-Ctrl-k", "Ctrl-Alt-k"),
            ("F5", "F5"),
            ("Enter", "Enter"),
        ] {
            let key = Key::parse(input).unwrap();
            assert_eq!(key.to_string(), shown, "{input}");
            assert_eq!(
                Key::parse(shown).unwrap(),
                key,
                "display re-parses: {shown}"
            );
        }
        for bad in ["", "Ctl-d", "F0", "F25", "Hyper-x", "jj"] {
            assert!(Key::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn defaults_are_unique_and_named() {
        let mut seen = HashMap::new();
        for a in Action::ALL {
            assert_eq!(Action::from_name(a.name()), Some(a));
            for k in a.spec().1 {
                let key = Key::parse(k).unwrap();
                assert_eq!(seen.insert(key, a), None, "{k} bound twice by default");
            }
        }
    }

    #[test]
    fn events_match_bindings() {
        let km = Keymap::default();
        assert_eq!(km.action(ev(KeyCode::Char('j'))), Some(Action::Down));
        assert_eq!(km.action(ev(KeyCode::Down)), Some(Action::Down));
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(km.action(ctrl_d), Some(Action::PageDown));
        // Shift is carried by the character, not the modifier.
        let shift_g = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(km.action(shift_g), Some(Action::Bottom));
        assert_eq!(km.action(ev(KeyCode::Char('w'))), None);
    }

    #[test]
    fn overrides_replace_unbind_and_steal() {
        let km = map(&[("down", &["x"]), ("open-link", &[]), ("search", &["j"])]).unwrap();
        assert_eq!(km.action(ev(KeyCode::Char('x'))), Some(Action::Down));
        assert_eq!(km.action(ev(KeyCode::Down)), None, "defaults replaced");
        assert_eq!(km.action(ev(KeyCode::Char('o'))), None, "unbound");
        assert!(km.hint(Action::OpenLink).is_none());
        assert_eq!(km.action(ev(KeyCode::Char('j'))), Some(Action::Search));
        assert_eq!(km.action(ev(KeyCode::Char('s'))), None);
        // Stealing a default key removes it from its old action.
        let km = map(&[("help", &["q"])]).unwrap();
        assert_eq!(km.action(ev(KeyCode::Char('q'))), Some(Action::Help));
        assert!(km.keys(Action::Quit).is_empty());
    }

    #[test]
    fn config_errors() {
        let err = |pairs: &[(&str, &[&str])]| map(pairs).err().unwrap().to_string();
        assert!(err(&[("jump", &["x"])]).contains("unknown action"));
        assert!(err(&[("down", &["Ctl-x"])]).contains("keys.down"));
        let both = err(&[("down", &["x"]), ("up", &["x"])]);
        assert!(both.contains("bound to both"), "{both}");
        assert!(err(&[("quit", &["Ctrl-C"])]).contains("always quits"));
    }
}
