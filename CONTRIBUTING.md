# Helping with cbr

Thank you! Reports, ideas and changes are welcome.

* **Something does not work:** open an issue. Say which system and version (`cbr --version`), what you
  did, what you expected and what happened. Remove passwords and tokens from logs first.
* **A security problem:** see [SECURITY.md](SECURITY.md), and not in a public issue.
* **A change:** open an issue first if it is large. Then send a pull request to `main`. Before that, run
  `cargo test` and `cargo clippy --all-targets -- -D warnings`, and the same in `desktop/` if you changed
  the app. New behaviour needs a test.
* **Style:** simple words in texts, comments that say why, and no new library where a few lines do.

What you send is under the license of the project, [Apache-2.0](LICENSE).
