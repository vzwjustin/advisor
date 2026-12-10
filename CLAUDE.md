# Advisor — Opus-led Agent Team (Claude Code Native)

## Environment & Commands

### Running tests
The repo is Rust-only (no Python package on `main`). Run everything with:
`make check` (clippy + fmt + `cargo test`), or just `cargo test --locked`.

After editing `src/assets/advisor.txt` or any prompt builder, regenerate snapshots:
`ADVISOR_UPDATE_SNAPSHOTS=1 cargo test write_advisor_prompt_snapshots -- --ignored`

After editing `src/assets/skill_asset_skill_md.txt`, regenerate the skill golden:
`ADVISOR_UPDATE_SNAPSHOTS=1 cargo test write_skill_strings -- --ignored`

### Local install (two-step)
```bash
cargo install --locked --force --path /Users/justinadams/Downloads/advisor
advisor install   # refreshes SKILL.md + CLAUDE.md nudge
```
Install from GitHub without cloning: `cargo install --locked --force --git https://github.com/vzwjustin/advisor`

### Git workflow
Uncommitted changes block rebase/merge every time — always stash first:
`git stash && git pull --rebase origin main && git stash pop`

### Advisor pipeline gotchas
- `SendMessage` with a string `message` **requires** a `summary` param or it errors: `summary is required when message is a string`
- Agent `model` field: only bare aliases (`opus`, `sonnet`, `haiku`) or full IDs (`claude-opus-5-5`) — mid-form strings like `opus-5-5` error (advisor CLI normalizes these automatically)
- `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1` must be set in env for TeamCreate/TeamDelete/SendMessage

### Large files (>800 LOC → 3-fix cap in advisor pipeline)
- `src/main.rs` ~3500 LOC
- `src/rank.rs` ~1500 LOC
- `src/install.rs` ~1100 LOC

### Cargo gotchas
`cargo test` accepts only one test-name pattern; `cargo test foo bar` errors — use single name or no filter.



Two-model team using Claude Code's TeamCreate/Agent/SendMessage. No external API calls.
Models configurable via `TeamConfig(advisor_model=, runner_model=)` — defaults: `claude-opus-5-5` / `claude-sonnet-5-5`. Claude Code's Agent() tool accepts bare aliases (`opus`, `sonnet`, `haiku`) for "always-latest" or full `claude-<family>-<version>` IDs to pin a specific version; mid-form strings like `opus-4-5` are not accepted.

## Team Roles

| Role | Default Model | Agent Type | Job |
|------|---------------|------------|-----|
| **Advisor** | Opus 5.5 (`claude-opus-5-5`) | `generalPurpose` | Glob+Grep discovery, ranks P1–P5, sizes runner pool, **writes a unique, file-aware prompt for every runner**, dispatches explore + fix waves, live dialogue with runners, verifies each output as it lands |
| **Runner** | Sonnet 5.5 (`claude-sonnet-5-5`) | `generalPurpose` | Reads files, finds issues, implements fixes. Each runner gets a domain-specific prompt from the advisor — not a generic template. Works ONLY on what the advisor hands it. In constant two-way conversation with the advisor (via team-lead relay). |

## Pipeline

### Step 1: Create Team

```
TeamDelete()  # clean slate
TeamCreate(name="review")
```

### Step 2: Spawn Opus advisor FIRST (no runners yet)

Opus does Glob+Grep structural discovery itself — cheap for its large
context window and the map is its to keep. It ranks files P1–P5 and
decides how many runners to spawn based on the codebase size (no
hardcoded default). It opens its report with `## Pool size: N — <rationale>`,
followed by a **Dispatch Plan** that includes a complete, custom prompt
for every runner — tailored to the files in that runner's batch using
context from its discovery pass.

```
Agent(
  name="advisor",
  subagent_type="generalPurpose",
  model="claude-opus-5-5",
  team_name="review",
  prompt=<build_advisor_prompt(config)>
)
```

The advisor prompt encodes interleaved thinking (reason between every
tool call, contemplate before committing, pivot when evidence reframes
the problem) and the full review-and-fix loop.

### Step 3: Spawn runners with the advisor's per-runner prompts

Wait for Opus's `## Pool size: N` and the **Dispatch Plan**. Spawn
exactly N runners using **Opus's verbatim per-runner prompts** — do
NOT substitute `build_runner_pool_prompt(...)`. The whole point of
having Opus go first is that each runner gets a powerful, domain-
specific briefing written by the strategist who just read the
structural map.

Runners are long-lived — reused across assignments for context accumulation.

```
Agent(
  name="runner-1",
  subagent_type="generalPurpose",
  model="claude-sonnet-5-5",
  team_name="review",
  run_in_background=true,
  prompt=<verbatim text from Opus's "### runner-1 / #### Prompt" block>
)
```

After spawning, tell Opus: `"Pool of N runners is up."`

### Step 4: Live dialogue — explore wave

Opus dispatches explore assignments to runners via `SendMessage(to='runner-N')`.
Runners send all replies — questions, progress pings, draft findings,
final reports — to **team-lead**, who relays each one verbatim to the
advisor. The advisor responds directly to the runner. Throughout:

- Runners ask questions when stuck, send progress pings (to team-lead → advisor)
- Opus answers in real time, shares context between runners
- Opus verifies each runner's output the moment it lands (CONFIRM / NARROW / REDIRECT)
- Opus proactively redirects runners that drift off-scope

### Step 5: Fix wave (if user asked for enhancements/fixes)

Opus reasons over all findings, builds a fix plan, then dispatches fix
assignments to the same runner pool. Runners implement changes, submit
diffs to Opus for review before finalizing.

### Step 6: Final report + shutdown

Opus sends the final structured report to team-lead. Shut down individually:

```
SendMessage({ to: "advisor",  message: { type: "shutdown_request" } })
SendMessage({ to: "runner-1", message: { type: "shutdown_request" } })
TeamDelete()
```

## Rules

1. **TeamDelete before TeamCreate** — one team at a time.
2. **Opus goes first** — no runners before Opus's first pass.
3. **No hardcoded pool size** — Opus decides every time.
4. **Runner prompts come from Opus, not a template** — use the per-runner prompts in Opus's dispatch plan verbatim.
5. **Runners work ONLY on what Opus hands them.**
6. **Live dialogue, not checkpoints** — runners talk to Opus constantly.
7. **Runner reports go to team-lead; team-lead relays to the advisor** — verbatim, the moment they arrive. Do not batch or summarize.
8. **Every prompt ends with SendMessage-back.**
9. **Shutdown individually, not broadcast.**
10. **Fence untrusted data** in Opus prompts (code blocks).

## Rust API

```rust
use advisor::default_team_config;          // TeamConfig with advisor_model/runner_model
use advisor::orchestrate::{
    build_advisor_agent,            // Opus agent spec
    build_advisor_prompt,           // Opus prompt (interleaved thinking + full loop)
    build_runner_pool_agents,       // Sonnet pool agent specs (fallback path)
    build_runner_pool_prompt,       // generic runner prompt (fallback only — live pipeline uses Opus's per-runner prompts)
    build_runner_dispatch_messages, // SendMessage specs per batch
    build_verify_message,           // SendMessage to resume advisor for verification
    render_pipeline,                // Print pipeline reference
};
```

## Activation

Invoke via `/advisor` slash command. Full protocol details in
`~/.claude/skills/advisor/SKILL.md`.

## Setup

```bash
bash scripts/setup.sh         # install stable toolchain + cargo build --locked
cargo test --locked           # run tests
cargo run -- <subcommand>     # run locally (e.g. version, plan, ui)
cargo install --locked --path . && advisor install   # install + wire SKILL.md
```

## Behavioral Guidelines

Reduce common LLM coding mistakes. Merge with project-specific instructions as needed.

Tradeoff: These guidelines bias toward caution over speed. For trivial tasks, use judgment.

### 1. Think Before Coding
Don't assume. Don't hide confusion. Surface tradeoffs.

Before implementing:
- State your assumptions explicitly. If uncertain, ask.
- If multiple interpretations exist, present them — don't pick silently.
- If a simpler approach exists, say so. Push back when warranted.
- If something is unclear, stop. Name what's confusing. Ask.

### 2. Simplicity First
Minimum code that solves the problem. Nothing speculative.
- No features beyond what was asked.
- No abstractions for single-use code.
- No "flexibility" or "configurability" that wasn't requested.
- No error handling for impossible scenarios.
- If you write 200 lines and it could be 50, rewrite it.

Ask yourself: "Would a senior engineer say this is overcomplicated?" If yes, simplify.

### 3. Surgical Changes
Touch only what you must. Clean up only your own mess.

When editing existing code:
- Don't "improve" adjacent code, comments, or formatting.
- Don't refactor things that aren't broken.
- Match existing style, even if you'd do it differently.
- If you notice unrelated dead code, mention it — don't delete it.

When your changes create orphans:
- Remove imports/variables/functions that YOUR changes made unused.
- Don't remove pre-existing dead code unless asked.

The test: Every changed line should trace directly to the user's request.

### 4. Goal-Driven Execution
Define success criteria. Loop until verified.

Transform tasks into verifiable goals:
- "Add validation" → "Write tests for invalid inputs, then make them pass"
- "Fix the bug" → "Write a test that reproduces it, then make it pass"
- "Refactor X" → "Ensure tests pass before and after"

For multi-step tasks, state a brief plan:
```
1. [Step] → verify: [check]
2. [Step] → verify: [check]
3. [Step] → verify: [check]
```

Strong success criteria let you loop independently. Weak criteria ("make it work") require constant clarification.

These guidelines are working if: fewer unnecessary changes in diffs, fewer rewrites due to overcomplication, and clarifying questions come before implementation rather than after mistakes.

## Token economy (rules for agents working in this repo)

Adapted from [Chisle](https://github.com/JayPokale/Chisle) (MIT, see `NOTICE`). The same text ships in the advisor, explorer and runner prompts: `src/assets/token_economy.txt` is the single source. Edit it there, then regenerate snapshots.

- Prose: fragments, no filler or hedging, causes as arrows. Keep paths, line numbers, code and error text exact.
- Thinking: short, only to decide. Don't restate the task or draft the reply while thinking.
- Reading: grep first, then read with offset and limit. Don't re-read unchanged files. Builds and tests: failures plus the summary line.
- Fixes: skip it if it needn't exist, reuse, standard library, native feature, installed dependency, then minimum code. Root cause, shortest diff.
- Never trim security findings, validation at trust boundaries, data-loss error handling, or required output formats. Use full sentences for security warnings and irreversible actions.
