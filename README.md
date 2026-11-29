# dear

A terminal RSS/Atom reader built with [ratatui](https://ratatui.rs), backed by SQLite.

## Usage

```sh
cargo run                                  # start the TUI
cargo run -- add https://blog.rust-lang.org/feed.xml --tag Rust --tag news
cargo run -- list | refresh | stats | plugins | keys | paths | remove <id>
cargo run -- cleanup [--days N]            # delete old read entries now
cargo run -- retag                         # recompute rule and keyword suggestions
cargo run -- import subscriptions.opml     # OPML from another reader
cargo run -- export [file.opml]            # OPML to a file, or stdout
```

### Keys

| Key                     | Action                        |
| ----------------------- | ----------------------------- |
| `j`/`k`, `↓`/`↑`        | move / scroll                 |
| `g`/`G`, `Home`/`End`   | top / bottom                  |
| `Ctrl-d`/`Ctrl-u`, PgDn/PgUp | page                     |
| `l`, `→`, `Enter`       | open                          |
| `J`/`K`, `n`/`p`        | next / previous entry         |
| `N`                     | next unread entry (or feed)   |
| `h`, `←`, `Esc`         | back                          |
| `Tab`, `1`–`4`          | dashboard / feeds / starred / tags |
| `a` / `e` / `d`         | add / edit / delete feed      |
| `e` on a tag            | rename tag (empty removes)    |
| `z` / `Z`               | collapse / expand tag / all   |
| `i` / `S` (Tags tab)    | mute tag / change sort        |
| `r` / `R`               | refresh feed / all feeds      |
| `m` / `M`               | toggle read / mark feed read  |
| `f`                     | star / unstar entry           |
| `t`                     | entry tags (keep, remove, add) |
| `x` / `X`               | archive entry / all in list   |
| `o`                     | open link in browser          |
| `/`                     | filter the current list       |
| `s`                     | search all entries (full text) |
| `?`                     | help                          |
| `q`                     | back, or quit at top level    |

## Configuration

TOML; see [`config.example.toml`](config.example.toml). `dear paths` prints where
dear looks for it.

While the TUI is open, feeds not fetched for `general.refresh_interval_mins`
(default 30) are refreshed automatically; set it to `0` to turn this off.

### Readability

The `[ui]` table controls how entries look:

- `reader_width` (default 78) and `reader_padding` (2) set the text column.
  Font size is up to your terminal (usually Ctrl+= / Ctrl+-).
- `line_spacing = 2` adds a blank row after each line of entry text.
- `high_contrast = true` uses bright colours, never fades secondary text,
  and shows the selection reversed instead of on a grey background.
- Colours are off when `NO_COLOR` is set (to anything but an empty string);
  `colors = true` or `false` in the config takes precedence. Without colour,
  unread entries and links are still marked by symbols, bold and underline.
- `[ui.theme]` overrides single colours: `text`, `muted`, `title`, `link`,
  `tag`, `feed`, `accent`, `key`, `error`, `border` and `highlight` (the
  selection background). Names (`light-cyan`), `#rrggbb` and 256-colour
  indexes work, and they apply even with colours otherwise off.

Links in entries are numbered, `[text][1]`, with their URLs listed at the
end, and both are drawn in the link colour.

### Custom keys

Every key above can be changed in the `[keys]` table of the config; run
`dear keys` to see action names and the keys currently bound to them:

```toml
[keys]
down = ["j", "Down", "Ctrl-n"]   # replaces the defaults for `down`
open-link = []                   # unbinds it
```

A key you assign is removed from the action that had it by default; binding
one key to two actions is an error. Key syntax: single characters (`G`, `/`),
names (`Enter`, `Esc`, `Tab`, `Space`, `Up`, `PageDown`, `F1`, ...) and
`Ctrl-` / `Alt-` prefixes. Ctrl-C always quits, and keys inside prompts and
forms are fixed. The footer and `?` help show the configured keys.

## Search

`s` searches every stored entry's title and text (not its HTML markup) with
SQLite's FTS5: every word must match, `"quoted words"` match as a phrase and
`word*` as a prefix. Words are stemmed, so `running` finds `run`, and accents
and case are ignored. Results are ranked by relevance, title matches first.
When that finds nothing (e.g. Chinese or Japanese text, or part of a word
like `script` in `JavaScript`), dear falls back to a plain substring search,
which also sees the HTML.
`/` still filters whatever list you're looking at.

## Fetching

dear tries to be a polite feed reader:

- It sends `If-None-Match` / `If-Modified-Since` with the validators from the
  last fetch, so unchanged feeds cost the server a `304 Not Modified`.
- At most `general.max_concurrent_fetches` feeds (default 4) are fetched at
  once, with at most `general.max_fetches_per_host` (default 1) requests to
  any one host.
- Auto-refreshes stay out of the status line unless something happened (new
  entries, an error, a moved or gone feed); a refresh you ask for always
  reports, including "no changes".
- Permanent redirects (301 / 308) update the stored feed URL; temporary ones
  don't.
- Failed fetches back off (5 minutes, doubling, up to a day), and a server's
  `429` / `503` `Retry-After` is honoured. Auto-refresh skips feeds that are
  backing off; a manual `r` / `R` retries them.
- A feed that returns `410 Gone` is marked `✗` and no longer refreshed
  automatically (or by `R` / `dear refresh`); `r` on it retries it.
- Requests identify as `dear/<version>`, with the project URL once
  `Cargo.toml` has a `repository`.

## Dashboard and archiving

The dashboard is an inbox: it shows every entry you haven't archived, with read
ones dimmed. `x` archives the selected entry (in the reader it archives and
returns to the list); `X` archives everything the current list shows, after a
confirmation, so `/` filter first to archive just the matches. Archiving marks
an entry read, and marking it unread (`m`) puts it back in the inbox. Archived
entries (`✓`) stay in their feed's list, tag and search, where `x`
un-archives them.

## Cleaning up old entries

Set `general.delete_read_after_days` (off by default) to delete archived
entries older than that many days. Starred entries and anything still on the
dashboard are never deleted. dear
remembers which entries it deleted (just the feed and guid), so a feed that
still lists one doesn't bring it back as unread. Cleanup runs when the TUI
starts, hourly while it is open, after `dear refresh`, and on demand with
`dear cleanup`. The lifetime read count is kept.

## Tags

A feed can have any number of tags, set in the Tags field (comma-separated)
when adding or editing a feed, or with `dear add --tag NAME` (repeatable).
Tag names ignore case and a leading `#`.

The Feeds tab lists untagged feeds first, then each feed tag as a row with
its feeds under it; a feed with several tags appears under each. Open a tag to
read all its feeds together; `r` / `M` on a tag refresh / mark read all of
them, and `e` renames it (an empty name removes it; renaming onto another tag
merges them). `z` collapses or expands a tag (also from one of its feeds) and
`Z` does all of them; collapsed tags are remembered. `/` matches tag names too.

The Tags tab (`4`) lists every tag: those on feeds, those on entries, and
muted ones, with unread / total counts, how many feeds have it, and how often
you removed it after dear applied it ("removed 2/9"). Open, rename, `M` and `/`
work as on the Feeds tab; `S` sorts by name, count or most recent entry, and
`i` mutes a tag (see below).

Entries get tags of their own, applied automatically: the entry's own
`<category>` values (`[tags] categories`, on by default), your
`[[tags.rules]]` (see `config.example.toml`), the `page-metadata` plugin, and
keywords (`[tags] keywords`, on by default): words frequent in an entry but
rare across your stored entries, with common English words and words from the
feed's title left out (up to `max_keywords`, default 3; they start once 20
entries are stored).
dear also learns from your tagging (`[tags] learned`, on by default): each tag
gets a profile from the entries you gave it or kept it on (and from its feeds,
if it's on at least two), and new entries similar to a profile get that tag
(up to `max_learned`, default 2). A tag needs 3 examples first; the more you
tag, the better it gets. Automatic tags are only learned from once you keep
them, so dear's guesses don't teach it more of the same.

Not everything is applied, some tags are only suggested (`~N` in lists, and
under the title in the reader):

- keywords that aren't already a tag (on a feed or an entry), so new words
  don't each become a tag;
- tags you mostly remove: once dear applied a tag at least 5 times and you
  removed it more than half of those, it's only suggested (judged per feed
  when that feed has 5 or more, else over all feeds). Accepting suggestions
  brings it back;
- muted tags (`i` on the Tags tab). Muting also turns the tag's automatic
  uses back into suggestions.

`t` opens the tags panel: `✓` tags are yours, `+` automatic, `?` suggested.
`y` keeps an automatic tag or accepts a suggestion, `n` removes or rejects,
`A` does `y` for all and `a` adds a tag. Removed and rejected tags are
remembered and never come back. Rules with `accept = true` apply their tag as
if you had added it; run `dear retag` after editing rules or to give older
entries keyword and learned tags. Everything here is offline.

OPML import turns folders into tags (a feed nested in several folders gets
each of them) and reads the `category` attribute; export nests each feed under
its first tag and lists all its tags in `category`.

## Plugins

Built in, enabled by name under `[plugins] enabled` (`dear plugins` lists
them):

- `strip-tracking`: remove `utm_*` and other tracking parameters from links.
- `reading-time`: show an estimated reading time at the top of each entry.
- `page-metadata`: suggest tags from each new entry's article page: its
  OpenGraph `article:tag` / `article:section`, JSON-LD `keywords` /
  `articleSection`, and `<meta name="keywords">` (keyword lists over 15 are
  treated as SEO stuffing and ignored). Off by default, since it fetches one
  page per new entry. To stay polite and safe with links from untrusted
  feeds: pages go through the same pool as feeds (feeds first, one request
  per host); at most 20 per feed refresh, and none for a feed's first fetch
  (its backlog); only the first 2 MB is read; redirects must stay on the
  page's host; a host that answers 429 / 503 gets no more page requests that
  round; and pages on private, loopback or link-local addresses are refused
  (checked on the resolved IP) unless the feed itself lives on that host.

Plugins implement `dear::plugin::Plugin`. Every hook has a no-op default:

```rust
pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str { "" }
    fn on_entries_fetched(&self, feed: &Feed, entries: &mut Vec<NewEntry>) {}
    fn on_render_entry(&self, entry: &Entry, body: &mut String) {}
    fn suggest_tags(&self, feed: &Feed, entry: &NewEntry, out: &mut Vec<Suggestion>) {}
    /// Ask dear to fetch each new entry's page and pass it to `on_page`.
    fn wants_pages(&self) -> bool { false }
    fn on_page(&self, url: &str, html: &str, out: &mut Vec<Suggestion>) {}
}
```

To add one, implement the trait in `src/plugin.rs` (or a new module), add it to
`plugin::builtin()`, and enable it by name under `[plugins] enabled`.

## Development

```sh
cargo nextest run
cargo clippy --all-targets -- -D warnings
cargo fmt
```

## Layout

- `config.rs` – TOML config
- `db.rs` – SQLite schema (versioned migrations via `user_version`) and queries
- `feed.rs` – HTTP fetch + `feed-rs` parsing (`Fetcher` trait for testing)
- `opml.rs` – OPML import/export
- `refresh.rs` – background fetching; DB writes stay on the main thread
- `plugin.rs` – plugin trait, registry, built-in plugins
- `tagging.rs` – tag suggestions from feed categories and `[[tags.rules]]`
- `keywords.rs` – keyword suggestions (stop words, TF-IDF) and vectors
- `learn.rs` – learned tag suggestions (per-tag profiles, cosine similarity)
- `page.rs` – tags from article pages' metadata (for the `page-metadata` plugin)
- `keys.rs` – actions, default key bindings and `[keys]` overrides
- `app.rs` – state and key handling (terminal-independent, unit tested)
- `theme.rs` – styles from `[ui]`: high contrast, `NO_COLOR`, `[ui.theme]`
- `ui.rs` – rendering; `tui.rs` – event loop

## License

MIT; see [LICENSE](LICENSE).
