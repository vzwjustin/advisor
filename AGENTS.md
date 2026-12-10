# Advisor — Agent Instructions

## Cursor Cloud specific instructions

### Environment install

The repo is **Rust-only** (`advisor-rs` / `Cargo.toml`). Use:

```bash
bash scripts/setup.sh
```

Cursor Cloud reads `.cursor/environment.json`, which runs that script before the
agent starts. The script is idempotent (safe to re-run).

### Quick reference

- **Setup / sync deps**: `bash scripts/setup.sh` (or `cargo build --locked` after toolchain is ready)
- **Toolchain**: `rust-toolchain.toml` pins `stable` (needs edition-2024 support — Rust 1.85+)
- **Build**: `cargo build`
- **Tests**: `cargo test --locked`
- **Lint**: `cargo clippy --all-targets -- -D warnings`
- **Format**: `cargo fmt --check`
- **All checks**: `make check` (clippy + fmt + test)
- **Run CLI**: `cargo run -- <subcommand>` (e.g. `version`, `plan`, `presets`, `ui`)
- **Web dashboard**: `cargo run -- ui --port 8765`

### Gotchas

- **Rust only**: there is no Python package or tooling; use `cargo test --locked`.
- **Zero runtime deps** for the binary — only the Rust toolchain is required to build.
- `Makefile` targets wrap `cargo` (see `make help` via targets in the Makefile).
- The `claude` and `codex` CLIs are not needed for development/testing — only for the live pipeline.
- If `cargo build` fails with `edition2024` / `idna_adapter`, run `rustup update stable` (handled by `scripts/setup.sh`).

## Token economy (rules for agents working in this repo)

Adapted from [Chisle](https://github.com/JayPokale/Chisle) (MIT, see `NOTICE`). The same text ships in the advisor, explorer and runner prompts: `src/assets/token_economy.txt` is the single source. Edit it there, then regenerate snapshots.

- Prose: fragments, no filler or hedging, causes as arrows. Keep paths, line numbers, code and error text exact.
- Thinking: short, only to decide. Don't restate the task or draft the reply while thinking.
- Reading: grep first, then read with offset and limit. Don't re-read unchanged files. Builds and tests: failures plus the summary line.
- Fixes: skip it if it needn't exist, reuse, standard library, native feature, installed dependency, then minimum code. Root cause, shortest diff.
- Never trim security findings, validation at trust boundaries, data-loss error handling, or required output formats. Use full sentences for security warnings and irreversible actions.
