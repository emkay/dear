# dear

A terminal RSS / Atom reader built with [ratatui](https://ratatui.rs), backed
by SQLite. Everything, including tagging, runs offline on your machine.

## Usage

```sh
cargo install --path .
dear                                  # start the TUI
dear add https://blog.rust-lang.org/feed.xml --tag rust
dear import subscriptions.opml        # or: dear export [file.opml]
dear refresh | list | remove ID | stats | cleanup [--days N]
dear retag                            # re-tag stored entries after changing [tags]
dear implications                     # propose [tags.implies] / [tags.aliases]
dear keys | plugins | paths
```

## Keys

| Key                       | Action                              |
| ------------------------- | ----------------------------------- |
| `j` / `k`, `l` / `h`      | move, open / back                   |
| `Tab`, `1`–`4`            | dashboard / feeds / starred / tags  |
| `J` / `K`, `N`            | next / previous entry, next unread  |
| `a` / `e` / `d`           | add / edit (rename tag) / delete    |
| `r` / `R`                 | refresh feed / all                  |
| `m` / `M`, `f`            | toggle read / mark list read, star  |
| `x` / `X`                 | archive entry / everything listed   |
| `t`                       | entry tags: keep, remove, add       |
| `/`, `s`                  | filter list, full-text search       |
| `o`                       | open link in browser                |
| `c`, then `Enter`         | mark tags, merge them into another  |
| `?`, `q`                  | all keys, back / quit               |

Every key can be rebound under `[keys]`; `dear keys` lists actions.

## Configuration

Optional TOML at the path `dear paths` prints. Every option is described in
[`config.example.toml`](config.example.toml): refresh interval, cleanup of
old entries, reader width and spacing, high contrast and colours (`NO_COLOR`
is honoured), plugins, tags and keys. Feeds are only fetched from the public
internet unless their host looks local (an IP, `nas`, `*.local`, ...) or is
listed in `private_hosts`.

## Tags

Feeds have tags you set; entries get tags automatically, from their
categories, your rules, distinctive words and phrases, article metadata
(`page-metadata` plugin), and what you tagged before. `t` shows an entry's
tags: `y` keeps, `n` removes (it won't come back), `a` adds. Tags you keep
removing, muted tags (`i` on the Tags tab) and new words are only suggested
(`~N`). To merge tags, mark them with `c` on the Tags tab and press
`Enter` on the tag to keep (renaming a tag onto another merges them too).
Case, hyphens and plurals don't make a different tag ("Video Games" is
"video game"); use `[tags.aliases]` for other names,
`[tags.implies]` to add related tags, and `ignore` to drop some.

## Docs

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) covers how dear works:
threads, database, fetching politeness, search, the tagging pipeline and
plugins.

## Development

```sh
cargo nextest run
cargo clippy --all-targets -- -D warnings
cargo fmt
```

## License

MIT; see [LICENSE](LICENSE).
