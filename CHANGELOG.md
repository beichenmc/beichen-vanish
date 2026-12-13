# Changelog

## Unreleased
- Add standalone `/vanish-list` and `/vanish-show [on|off]` roots (plus `/vanish show`): `vanish-list` mirrors `/vanish list`; `vanish-show` toggles whether the sender sees vanished players (session-scoped, requires `sv.see`, never grants sight the permission denies).
- Declare `sv.*` manifest permission defaults (`sv.notoggle` = `false`) and apply explicit-deny precedence everywhere: an explicit deny wins over OP/defaults, and an explicit `sv.notoggle` grant now protects operator targets too.
- Tab completion offers `show` (and `show on|off`) only with effective `sv.see`; `/vanish-show` completes `on|off` for permitted senders.

## v0.1.3 (2026-12-11)
- Add `/vanish on|off [player]`, `/vanish list`, and `/vanish reload` subcommands.
- Add permission-aware tab completion that never leaks vanished players to viewers without `sv.see`.
- Make `prevent_chat`, `chat_blocked_message`, `admin_silent_join`, `admin_silent_quit`, `already_vanished`, and `not_vanished` configurable in `config.yml`, muting `AsyncChat` when `prevent_chat` is disabled.
- Normalize UUID casing across vanish state lookups and add unit test suite.
