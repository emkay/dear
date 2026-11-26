I'd like to create a RSS reader that has a TUI using `ratatui`. Config files should use TOML. It will be written in rust. for the database let's use sqlite.

MVP features:

* adding / editing / deleting RSS feeds and storing them in the database
* rendering an entry of the feed in the terminal
* a dashboard page to see what is unread
* vim like keyindings, but arrow keys also work
* saving a count of read and unread

Let's leave some choices open and make sure we can extend it using a plugin interface.

Tests should be ran using nextest https://nexte.st/. Let's make sure we are checking and fixing any clippy errors as we are going.
