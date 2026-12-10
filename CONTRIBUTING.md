# Contributing to advisor

Thanks for your interest in improving advisor! This is a small, focused
project; most contributions land in under a week. Here's how to get going.

## Prerequisites

- [Rust](https://rustup.rs/) **1.85+** (stable; see `rust-toolchain.toml`)
- `git`

## First-time setup

```bash
git clone https://github.com/vzwjustin/advisor
cd advisor
bash scripts/setup.sh    # installs stable toolchain + cargo build --locked
```

Optional: `cargo install --path .` to put `advisor` on your PATH.

## The dev loop

```bash
make check           # clippy + fmt + cargo test — must pass before PR
make test            # cargo test
make format          # cargo fmt
make lint            # cargo clippy
```

GitHub Actions workflows are currently removed (restore them from git
history to re-enable), so `make check` locally is the gate.

## Project layout

See [`docs/architecture.md`](docs/architecture.md) for the module
dependency graph and runtime flow.

- `src/` — source
  - `main.rs` — CLI entry point (clap)
  - `rank.rs` / `focus.rs` / `verify.rs` — core logic (pure functions)
  - `install.rs` — `~/.claude/CLAUDE.md` + `~/.claude/skills/advisor/SKILL.md` IO
  - `orchestrate/` — prompt builders + dispatch helpers
  - `assets/advisor.txt` — the Opus advisor prompt body (edit this as
    prose, NOT as a Rust string)
  - `style.rs` — ANSI color helpers (opt out via `NO_COLOR=1`)
- Unit tests live next to the code in `#[cfg(test)] mod tests` blocks
- `tests/parity/`, `tests/snapshots/` — golden files the unit tests compare against
- `docs/` — `architecture.md`, `prompts.md` (contributor reference only)

## Writing code

### Style
- All source must pass `cargo fmt --check` (edition 2024 style).
- All source must pass `cargo clippy --all-targets -- -D warnings`.
- No `unsafe` without a `// SAFETY:` comment explaining why it holds.
- Prompt builders are pure strings-in / strings-out — no I/O.

### Commits
- Small, logically coherent commits. Squash WIP noise before pushing.
- Conventional-commit subjects are welcome but not required.

### Tests
- Every new feature needs a test. Every bug fix needs a regression test.
- Assert on the `Err` value (`assert!(matches!(r, Err(..)))`) rather than
  `unwrap()`-ing and expecting a panic.
- Golden files change only on purpose: regenerate them with
  `ADVISOR_UPDATE_SNAPSHOTS=1 cargo test <writer> -- --ignored` (see
  `CLAUDE.md`) and review the diff.

## Modifying prompts

The Opus advisor's system prompt lives in
`src/assets/advisor.txt`. **Before editing**:

1. Read [`docs/prompts.md`](docs/prompts.md) — it explains *why* the
   prompt looks the way it does (fenced user goal, pre-finding grep
   requirement, live-dialogue framing, etc.).
2. Run the full test suite after any change — many tests assert specific
   substrings in the rendered prompt. If your change invalidates one of
   those assertions, update the test *and* note the behavioral change in
   the PR description.
3. Test with BOTH an empty `context` and a populated `context` (the fenced
   goal block is conditional).

## Reporting bugs & filing feature requests

Use the GitHub issue templates under `.github/ISSUE_TEMPLATE/`.

For **suspected security issues**, see [`SECURITY.md`](SECURITY.md) — do
not file a public issue.

## Releasing (maintainers)

1. Update `CHANGELOG.md` — move entries under `## [Unreleased]` to a new
   `## [X.Y.Z] - YYYY-MM-DD` section.
2. Bump `version` in `Cargo.toml`, then run `make release-check`.
3. Commit, tag, push:
   ```bash
   git commit -am "Release X.Y.Z"
   git tag vX.Y.Z
   git push origin main --tags
   ```
4. Users install the tag with
   `cargo install --locked --git https://github.com/vzwjustin/advisor --tag vX.Y.Z`.
