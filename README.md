# beichen-vanish

Independent Rust/WASM visibility plugin for BeichenMC with SuperVanish-compatible commands/config (`/vanish`, per-viewer hiding, silent chests).

Target runtime: **BeichenMC `v0.4.1` (MC 26.4)** (`beichenmc:plugin@0.14.0` WIT / `wasm32-wasip2`).

## Commands & permissions

- `/vanish [on|off] [player]` (`sv.use` / `sv.others`), `/vanish list` and `/vanish-list` (`sv.list` or `sv.see`), `/vanish show [on|off]` and `/vanish-show [on|off]` (toggle whether the sender sees vanished players; `sv.see` required, session-scoped), `/vanish reload` (`sv.reload`). Aliases: `/v`, `/sv`, `/supervanish`.
- Manifest defaults: `sv.use`/`sv.others`/`sv.see`/`sv.list`/`sv.reload` = `op`, `sv.notoggle` = `false` (only an explicit grant protects a target, operators included). An explicit deny of any node wins over OP and defaults.

## Build

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
```

Output component: `target/wasm32-wasip2/release/vanish.wasm`

## Interoperability Notice

This is an independent Rust implementation built for BeichenMC. No upstream source code is copied or bundled. Not affiliated with or endorsed by SuperVanish or its authors.

## License

MIT License (see `LICENSE`).
