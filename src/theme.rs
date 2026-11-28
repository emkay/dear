//! Colours and text styles, built from the `[ui]` config.
//!
//! Every style the UI draws with comes from here, so `high_contrast`,
//! `colors = false` (or `NO_COLOR`) and `[ui.theme]` overrides apply
//! everywhere at once.

use anyhow::{Result, anyhow};
use ratatui::style::{Color, Modifier, Style};

use crate::config::Ui;

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Entry body text.
    pub text: Style,
    /// Secondary text: dates, metadata, hints, read entries.
    pub muted: Style,
    /// Entry titles in the reader and unread titles in lists.
    pub title: Style,
    pub link: Style,
    pub tag: Style,
    pub feed: Style,
    /// Unread markers and counts.
    pub accent: Style,
    /// Key names, stars, suggestions, status messages.
    pub key: Style,
    pub error: Style,
    /// The selected row.
    pub highlight: Style,
    /// The reader's side borders.
    pub border: Style,
}

impl Theme {
    pub fn new(ui: &Ui) -> Result<Self> {
        let mut t = if ui.high_contrast {
            Self::high_contrast()
        } else {
            Self::standard()
        };
        if !ui.colors.unwrap_or(true) {
            t.strip_colors();
        }
        t.apply_overrides(ui)?;
        Ok(t)
    }

    fn standard() -> Self {
        Self {
            text: Style::new(),
            // Gray rather than the DIM modifier, which many terminals render
            // too dark to read comfortably.
            muted: Style::new().fg(Color::Gray),
            title: Style::new().add_modifier(Modifier::BOLD),
            link: Style::new()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::UNDERLINED),
            tag: Style::new().fg(Color::LightBlue),
            feed: Style::new().fg(Color::LightMagenta),
            accent: Style::new().fg(Color::Cyan),
            key: Style::new().fg(Color::Yellow),
            error: Style::new().fg(Color::LightRed),
            highlight: Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
            border: Style::new().fg(Color::DarkGray),
        }
    }

    /// Bright colours only, nothing faded, and a reversed selection that
    /// doesn't depend on the background colour.
    fn high_contrast() -> Self {
        let bold = Modifier::BOLD;
        Self {
            text: Style::new(),
            muted: Style::new(),
            title: Style::new().add_modifier(bold | Modifier::UNDERLINED),
            link: Style::new()
                .fg(Color::LightCyan)
                .add_modifier(bold | Modifier::UNDERLINED),
            tag: Style::new().fg(Color::LightBlue).add_modifier(bold),
            feed: Style::new().fg(Color::LightMagenta),
            accent: Style::new().fg(Color::LightCyan).add_modifier(bold),
            key: Style::new().fg(Color::LightYellow).add_modifier(bold),
            error: Style::new().fg(Color::LightRed).add_modifier(bold),
            highlight: Style::new().add_modifier(bold | Modifier::REVERSED),
            border: Style::new(),
        }
    }

    /// Drop every built-in colour, keeping bold/underline/reverse so
    /// the UI still reads without colour.
    fn strip_colors(&mut self) {
        for s in self.styles_mut() {
            *s = Style {
                fg: None,
                bg: None,
                ..*s
            };
        }
        self.highlight = self.highlight.add_modifier(Modifier::REVERSED);
    }

    /// `[ui.theme]` colours. Applied after `colors = false`, as `NO_COLOR`
    /// asks: explicit user configuration wins.
    fn apply_overrides(&mut self, ui: &Ui) -> Result<()> {
        let c = &ui.theme;
        let fg = [
            ("text", &c.text, &mut self.text),
            ("muted", &c.muted, &mut self.muted),
            ("title", &c.title, &mut self.title),
            ("link", &c.link, &mut self.link),
            ("tag", &c.tag, &mut self.tag),
            ("feed", &c.feed, &mut self.feed),
            ("accent", &c.accent, &mut self.accent),
            ("key", &c.key, &mut self.key),
            ("error", &c.error, &mut self.error),
            ("border", &c.border, &mut self.border),
        ];
        for (name, value, style) in fg {
            if let Some(color) = parse_color(name, value.as_deref())? {
                *style = style.fg(color);
            }
        }
        if let Some(color) = parse_color("highlight", c.highlight.as_deref())? {
            self.highlight = self.highlight.bg(color).remove_modifier(Modifier::REVERSED);
        }
        Ok(())
    }

    fn styles_mut(&mut self) -> [&mut Style; 11] {
        [
            &mut self.text,
            &mut self.muted,
            &mut self.title,
            &mut self.link,
            &mut self.tag,
            &mut self.feed,
            &mut self.accent,
            &mut self.key,
            &mut self.error,
            &mut self.highlight,
            &mut self.border,
        ]
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::standard()
    }
}

/// A colour name ("light-cyan"), `#rrggbb`, or 256-colour index ("208").
fn parse_color(name: &str, value: Option<&str>) -> Result<Option<Color>> {
    value
        .map(|v| {
            v.parse::<Color>()
                .map_err(|_| anyhow!("ui.theme.{name}: unknown colour {v:?}"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn theme(toml: &str) -> Theme {
        Theme::new(&Config::parse(toml).unwrap().ui).unwrap()
    }

    #[test]
    fn nothing_is_dimmed() {
        for mut t in [theme(""), theme("[ui]\nhigh_contrast = true")] {
            for s in t.styles_mut() {
                assert!(!s.add_modifier.contains(Modifier::DIM), "{s:?}");
            }
        }
    }

    #[test]
    fn high_contrast_reverses_selection() {
        let t = theme("[ui]\nhigh_contrast = true");
        assert!(t.highlight.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(t.highlight.bg, None);
        assert_eq!(t.muted, Style::new(), "secondary text at full strength");
    }

    #[test]
    fn no_colors_keeps_modifiers_and_overrides() {
        let t = theme("[ui]\ncolors = false\n[ui.theme]\nlink = \"#ff8800\"");
        assert_eq!(t.tag.fg, None);
        assert_eq!(t.highlight.bg, None);
        assert!(t.highlight.add_modifier.contains(Modifier::REVERSED));
        assert!(t.title.add_modifier.contains(Modifier::BOLD));
        assert_eq!(t.link.fg, Some(Color::Rgb(0xff, 0x88, 0x00)));
        assert!(t.link.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn overrides() {
        let t = theme("[ui.theme]\ntext = \"white\"\nmuted = \"250\"\nhighlight = \"blue\"");
        assert_eq!(t.text.fg, Some(Color::White));
        assert_eq!(t.muted.fg, Some(Color::Indexed(250)));
        assert_eq!(t.highlight.bg, Some(Color::Blue));
        let err = Config::parse("[ui.theme]\nlink = \"bluish\"").unwrap_err();
        assert!(err.to_string().contains("ui.theme.link"), "{err}");
        assert!(Config::parse("[ui.theme]\nbogus = \"red\"").is_err());
    }
}
