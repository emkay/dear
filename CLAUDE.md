# dear

Rust TUI RSS reader (ratatui + SQLite via rusqlite + TOML config). See docs/ARCHITECTURE.md for layout and how it works.

- Run tests with `cargo nextest run` (not `cargo test`).
- Keep `cargo clippy --all-targets -- -D warnings` clean and run `cargo fmt` after every change.
- Use `ratatui::crossterm` instead of adding a direct crossterm dependency, so the versions can't drift apart.
- Schema changes: append a new entry to `MIGRATIONS` in `src/db.rs`; never edit existing ones.
- Keep `App` free of terminal I/O so key handling stays unit-testable; side effects go through
  `refresh_queue` / `open_request` and are handled in `tui.rs`.
