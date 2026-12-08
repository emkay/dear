# Architecture

How dear is put together, and how its less obvious parts behave. For using
dear, see the [README](../README.md) and
[`config.example.toml`](../config.example.toml).

## Overview

dear is a single binary on a library crate (`src/lib.rs`). The binary
(`main.rs`) parses the command line; with no command it starts the TUI.

```
          ┌────────── tui.rs (event loop) ──────────┐
 keys ──▶ │ app.rs: App (state, key handling)       │ ──▶ ui.rs (draws App)
          │   refresh_queue / page_queue / open_req │
          └───────────────┬─────────────────────────┘
                          │ jobs              ▲ results (channel)
                          ▼                   │
               refresh.rs: Refresher (worker threads: fetch + parse)
                          │
                   feed.rs: Fetcher (HTTP)
 db.rs (SQLite) ◀── all writes happen on the main thread
```

- **`App` does no terminal I/O.** Keys go through `App::handle_key`, which
  changes state and, for side effects, fills `refresh_queue`, `page_queue`
  or `open_request`. `tui.rs` drains those (starting fetches, opening the
  browser), so key handling is unit tested without a terminal.
- **Workers never touch the database.** `Refresher` runs a fixed pool of
  threads that fetch and parse feeds, run plugins' `on_entries_fetched`, and
  read each entry for keywords (`keywords::analyze`: terms, spellings,
  stemmed text), so the UI thread only stores and scores. Results come
  back over a channel and are stored on the main
  thread by `refresh::store`. Each loop pass stores every finished result
  (`App::store_fetch` / `store_page`), then reloads the view once
  (`App::refresh_view`). The `dear refresh` command uses the same pool.
- **The view is loaded once and filtered in memory.** `App::load` reads only
  what the current view shows; `App::present` applies the filter and
  places the cursor, so typing a filter doesn't query the database.
- **Long jobs don't hold the write lock.** `dear retag` and the keyword
  recount work everything out first and take SQLite's write lock only to
  write, so a TUI running at the same time isn't locked out.
- **Keys are handled per kind of list.** `View::list_kind` groups the views
  (entry lists, feed list, Tags tab, reader), and the `Row` trait gives
  each list's rows a `Key`, so the cursor, "next unread" and finding a row
  after a reload are written once. `App::perform` handles movement in
  `navigate`, and each other action in its own method that states which
  views it applies to: actions on "the feed" (edit, delete, refresh, mark
  read) only apply where there is one (the feed list, a feed's entries and
  its reader), never to the feed of an entry in a mixed list. One-line
  inputs (filter, search, add tag, rename tag) are all `Mode::Prompt`.
- **`ui.rs` only reads `App`**, apart from recording the list height for
  paging, the list's scroll offset (so it only scrolls when the cursor
  would leave the screen), clamping scroll positions, and recording where
  the reader drew its links (`App::hyperlinks`).
- **Links in the reader are clickable** through OSC 8 terminal hyperlinks
  (`ui.hyperlinks`). ratatui would count the escape sequences as text, so
  the reader wraps its own lines (every row and link position is known),
  and after each frame `tui.rs` writes the link cells again wrapped in
  OSC 8, with the same text and style, whenever the links or their cells
  changed; links no longer shown are written plainly. Only `http(s)` URLs
  of printable ASCII are passed on. html2text is told not to wrap the
  footnote URLs, so each is one link however long.

## Modules

| Module        | What it does |
| ------------- | ------------ |
| `main.rs`     | Command line (`clap`), the non-TUI commands |
| `tui.rs`      | Event loop: keys, ticks, auto-refresh, cleanup, worker results |
| `app.rs`      | `App`: views, navigation stack, modes, key handling |
| `ui.rs`       | Rendering with ratatui |
| `keys.rs`     | Actions, default bindings, `[keys]` overrides |
| `theme.rs`    | Styles from `[ui]`: high contrast, `NO_COLOR`, `[ui.theme]` |
| `config.rs`   | TOML config, paths |
| `db.rs`       | SQLite schema, migrations, every query |
| `model.rs`    | Plain data types shared by the others |
| `feed.rs`     | HTTP (`Fetcher` trait, `ureq`), feed parsing (`feed-rs`) |
| `html.rs`     | Forgiving HTML scanner: blocks and runs, plain text, entities |
| `refresh.rs`  | Worker pool, per-host limits, backoff, storing results |
| `opml.rs`     | OPML import / export |
| `plugin.rs`   | Plugin trait, registry, built-in plugins |
| `page.rs`     | Tags from an article page's metadata (`page-metadata`) |
| `tagging.rs`  | `Tagger`: tag sources, rules, aliases, junk, implications |
| `keywords.rs` | Word and phrase counting, stemming, TF-IDF, vectors |
| `learn.rs`    | Learned tag profiles (centroids, cosine similarity) |

## Database

One SQLite file (WAL mode; path from `dear paths`). The schema is the list
of `MIGRATIONS` in `db.rs`; `PRAGMA user_version` records how many have
run. Migrations only ever get appended, and run under the write lock so two
dear processes opening the same file don't both migrate.

Main tables:

- `feeds`, `entries` (`archived`, `read`, `starred` flags), and
  `deleted_entries` (feed + guid of entries cleanup deleted, so a feed still
  listing them doesn't bring them back).
- `tags`, `feed_tags` (tags you set on feeds), `entry_tags` (tags on single
  entries, with a `state` and a `source`; see below), and
  `entry_categories` (each entry's own `<category>` values, so category tags
  can be recomputed).
- `entries_fts`: an FTS5 index (contentless, Porter stemming) of titles and
  text, filled from Rust because the HTML is turned into text first.
- `entry_terms`: each entry's keyword terms and weighted counts, stored with
  the entry (same transaction) and deleted with it. A term's document
  frequency is a count of its rows, and the documents are all entries, so
  the numbers can't drift; learned profiles read these instead of
  re-reading HTML.
- `counters`: lifetime read count, the version of the keyword counting and
  of tag keys the stored rows came from, and a tag-model version that
  changes whenever you change tags.

At open, dear indexes any entries missing from the search index, recounts
`entry_terms` if `keywords::VERSION` changed, and fills in missing tag keys.

## Fetching

dear tries to be a polite client:

- Conditional requests (`If-None-Match` / `If-Modified-Since`), so unchanged
  feeds cost a `304`.
- At most `max_concurrent_fetches` requests at once, and
  `max_fetches_per_host` to any one host.
- Failures back off (5 minutes, doubling, up to a day); `429` / `503`
  `Retry-After` is honoured. Auto-refresh skips feeds that are backing off;
  a manual refresh retries them.
- A host answering `429` / `503` gets no more requests for a while
  (`Retry-After`, else 15 minutes): its other queued feeds are reported
  throttled without a request, and back off the same way.
- `410 Gone` marks a feed gone; it's skipped until you refresh it by hand.
  Permanent redirects update the stored URL (and keep the new URL's
  validators). A URL the server only writes differently
  (`https://example.com` and `https://example.com/`) isn't a move.
- Requests identify as `dear/<version>`.

Auto-refresh results stay out of the status line unless something happened.

### Untrusted URLs

Feeds, their redirects, imported OPML files and the article pages feeds link
to all come from outside, so by default requests only reach the public
internet. A resolver drops non-public addresses (loopback, private,
link-local, CGNAT, multicast, reserved, and IPv6 forms embedding them:
mapped, compatible, NAT64, 6to4), and ureq connects only to what it
returns, which also defeats DNS rebinding. A public feed can't redirect to a
local name either, so it can't be moved onto one.

A feed whose own URL is obviously local (a private IP, `localhost`, a name
without dots, or `.local` / `.lan` / `.home.arpa` / `.internal`), or whose
host is in `general.private_hosts`, may use private addresses, and so may
article pages on that same host.

Behind a proxy from the environment (`HTTP_PROXY` etc.), ureq only resolves
the proxy, so the proxy's own address is let through and the target's
addresses are checked before the request (the proxy resolves them again, so
rebinding isn't covered there). Feeds are cut to their first 1,000 entries.

### Article pages

The `page-metadata` plugin asks for each new entry's article page. Pages go
through the same pool (feeds first, one request per host); at most 20 per
feed refresh and none on a feed's first fetch (its backlog); only the first
2 MB is read; redirects must stay on the page's host; and a host answering
`429` / `503` gets no more requests for a while (see above).

## Search

`s` uses FTS5: every word must match, `"quoted words"` are phrases, `word*`
prefixes; words are stemmed and accents and case ignored, ranked by
relevance with title matches first. When that finds nothing (text without
spaces between words, or part of a word), it falls back to a substring
search over the HTML.

## Tags

A tag is a row in `tags`. Names are tidied (`model::tag_name`), and two
names are the same tag when their `tag_key` matches: case, `-` / `_` versus
spaces, and the plural of the last word don't count ("Video Games" is
"video game", "stories" is "story"). The plural rule is deliberately
cautious: plain ASCII words of four letters or more, and not words that
only end in s ("news", "series", "status", "analysis", "class"). Acronyms
with a lowercase s are plurals too ("APIs" is "API"), told apart by case.
All lowercase ("apis") can't be told from "analysis" by spelling, so its key
keeps the s; lookups then fall back to an acronym tag without it ("API"),
a new acronym tag takes over a stored lowercase plural, and `merge_tags`
merges ones already stored.
The key is
stored in `tags.key` (SQL can't compute it), filled in at open for tags
without one, and recomputed when `TAG_KEY_VERSION` changes. Tags are looked
up by key, so "machine-learning" or "Machine Learnings" lands on an existing
"Machine Learning". At startup, and in `dear retag`, tags that are the same
by key or stored under an `[tags.aliases]` name are merged into the oldest.

Feed tags apply to all of a feed's entries. Entry tags have a `state`:

| state       | meaning |
| ----------- | ------- |
| `auto`      | applied by dear; counts as a tag everywhere |
| `accepted`  | added or kept by you (or an `accept = true` rule) |
| `suggested` | waiting for you; shown as `~N` |
| `rejected`  | removed or rejected; never suggested again |

and a `source`: `category`, `rule`, `keyword`, `learned`, `page`, `plugin`,
`implied` or `user`.

Renaming a tag onto another merges them, and so does marking tags on the
Tags tab and picking one to merge them into (`Db::merge_tags_into`, one
transaction); where an entry has both, the stronger decision stays (yours,
accepted or rejected, over auto over suggested), and a mute carries over. Clearing a tag's name removes it from
its feeds and rejects it on its entries, so refreshes don't bring it back.

### Where tags come from

On each refresh, for every entry the feed lists (keywords and learned tags
only for new entries):

1. **Categories**: the entry's own `<category>` values.
2. **Rules**: `[[tags.rules]]`, a regex or word list over chosen fields,
   with `min` and `unless`.
3. **Plugins**: `Plugin::suggest_tags`, and later `on_page` for article
   pages.
4. **Keywords** (`keywords.rs`, below).
5. **Learned** (`learn.rs`): each tag has a profile, the average TF-IDF
   vector of up to 100 recent entries with it (tagged by you, or through its
   feeds if it's on at least two). New entries whose cosine similarity to a
   profile is at least 0.25 get that tag. A tag needs 3 examples. Automatic
   tags are not examples, so dear's guesses don't teach it more of the same;
   nor are tags an `accept = true` rule applied (they are the rule's, not
   yours). Profiles are cached until the tag-model version changes (you
   changed tags) or 50 entries arrived since they were built.

`Tagger::finish` then tidies the entry's list: aliases are replaced; junk is
dropped unless a rule produced it (built-in names like "Uncategorized", your
`ignore` list, names without letters, the feed's own name, more than 40
characters or 4 words); duplicates by key merge (an `accept` wins); keywords
that are part of another of the entry's tags go ("grand theft" beside
"Grand Theft Auto"); and `[tags.implies]` adds implied tags (source
`implied`), transitively, for these and for the tags you gave the entry.

### Applied or suggested

`db::may_auto` decides, per tag and entry:

- Muted tags are only suggested.
- Keywords are applied only when the tag is in use (on a feed, or applied
  to another entry); otherwise every new word would become a tag.
- A tag you mostly remove is only suggested: once dear decided it at least
  5 times (applied it, or suggested it and you decided) and you removed or
  rejected more than half, judged per feed when that feed has 5 or more and
  over all feeds otherwise. These counts come from the stored rows
  (`source != 'user'`, `state != 'suggested'`), so they cover entries still
  stored.

A tag only moves up (suggested, auto, accepted); a rejection is never
undone. `dear retag` recomputes every stored entry's tags (categories from
`entry_categories`, implications from your tags too) and adds them as a
refresh would; only then does it remove undecided (suggested and auto)
category, rule, keyword, learned and implied tags it no longer finds, so
`may_auto` sees the full history for every entry.

### Keywords

`keywords::terms` counts an entry's terms when it is fetched:

- Words are split on anything but letters, digits, `+`, `#` and
  apostrophes; possessives lose their `'s`; words under 3 or over 30
  characters, numbers and stop words (and words stemming like one, so
  "updated" goes with "update") are dropped; the rest are stemmed
  (Snowball English, so "runtimes" and "runtime" are one term).
- HTML is read by `html::blocks`: text in blocks (paragraphs, list items,
  headings, ...) of runs, emphasised or not. It decodes numeric and named
  entities, skips comments, scripts and styles (even unclosed or
  self-closing), and resets emphasis at each block. Search indexing and
  rules use the same scanner (`html::plain_text`).
- Weights, in halves: a body word counts 2, a word in a heading, emphasis,
  link text or the first block 3, a title word 6.
- Two adjacent kept words form a phrase ("pattern match") when the phrase
  occurs twice or in the title. Stop words, punctuation and block
  boundaries break phrases; hyphens and inline markup (a link, bold) don't,
  and sentences flow through inline markup too, so a name in a link counts.
- At most 300 terms per entry, by count.

`keywords::rank` scores the terms of a new entry once 20 entries are
counted: count × idf (`ln(docs / df)`), for terms counting at least 4 and in
2 to a fifth of entries. Terms naming a tag in use score double and may be
in up to half of all entries; phrases score 1.5×; names (capitalized
everywhere in the body, at least once mid-sentence) 1.5×. Words in the
feed's title are skipped.

Terms are counted on the worker after plugins changed the entries, and
stored with them.

A term names a tag in use (`tagging::Known`) only if the entry spells it as
that tag (by `tag_key`): stems are loose, and "universities" shares
"univers" with the tag "Universe". Tags whose names have words a term
can't ("The Verge", "AI Safety") are known by their other words, when the
entry has the whole name; a tag spelled exactly as the term wins over
those.

`Tagger::keyword_suggestions` walks the ranking: it skips terms sharing a
word with one already picked; spells a term as the tag it names, as a
longer tag in use if the entry contains that whole name, or else as the
entry most often writes it (keeping capitals for names); and skips the
feed's boilerplate, words in more than 40% of a feed's entries (once it has
10), counted with the search index.

### Implications from your tags

`dear implications` reads `Db::tag_pairs`: for each pair of tags, their
entries and shared entries (through feed tags and tags you accepted, not
automatic ones). It proposes `a` implies `b` when `a` has at least 5 entries,
90% of them have `b`, and the shared entries come from at least two feeds;
two tags on exactly the same entries are proposed as aliases instead.
Pairs the config already covers are left out.

## Plugins

Plugins are compiled in and enabled by name (`[plugins] enabled`). Every
hook has a no-op default:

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

To add one, implement the trait in `plugin.rs` (or a new module) and add it
to `plugin::builtin()`. `on_page` runs on a worker thread.

## Cleanup

With `general.delete_read_after_days`, archived, unstarred entries older
than that (by publish date, else fetch date) are deleted at TUI start,
hourly while it runs, after `dear refresh`, and by `dear cleanup`. Their
feed and guid go to `deleted_entries`; their terms, categories and tags go
with them, and tags nothing else has are pruned. A deleted entry's record
is dropped once its feed no longer lists it and it is over 30 days old
(`Db::forget_deleted`, on each successful fetch), so the table doesn't grow
forever.

## Testing

`cargo nextest run`. Tests use in-memory databases and a `Fetcher` stand-in
(`FnFetcher`), so nothing touches the network; `App` is driven by key events
and `ui.rs` renders into ratatui's test backend.
