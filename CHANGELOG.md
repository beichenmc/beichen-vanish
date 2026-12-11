# Changelog

## v0.1.3 (2026-12-11)
- Add `/vanish on|off [player]`, `/vanish list`, and `/vanish reload` subcommands.
- Add permission-aware tab completion that never leaks vanished players to viewers without `sv.see`.
- Make `prevent_chat`, `chat_blocked_message`, `admin_silent_join`, `admin_silent_quit`, `already_vanished`, and `not_vanished` configurable in `config.yml`, muting `AsyncChat` when `prevent_chat` is disabled.
- Normalize UUID casing across vanish state lookups and add unit test suite.
