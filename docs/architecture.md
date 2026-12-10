# advisor — architecture

## Module dependency graph

```
┌─────────────────┐
│     main.rs     │  ← CLI entry point (clap, subcommands, stdin piping)
│  (advisor CLI)  │
└────────┬────────┘
         │
         │ uses
         ▼
┌─────────────────────────────────────────────────────────────────┐
│                         Top-level modules                       │
│                                                                 │
│  ┌──────────┐  ┌──────────┐  ┌──────────┐  ┌──────────┐         │
│  │ install  │  │   rank   │  │  focus   │  │  verify  │         │
│  │          │  │          │  │          │  │          │         │
│  │ nudge +  │  │ scoring  │  │ batching │  │ findings │         │
│  │ skill IO │  │ priority │  │ plan gen │  │ parsing  │         │
│  └────┬─────┘  └────┬─────┘  └────┬─────┘  └────┬─────┘         │
│       │             │             │             │               │
│       └─────────────┴─────────────┴─────────────┘               │
│                           │                                     │
│                           ▼                                     │
│                  ┌──────────────────┐                           │
│                  │   style.rs       │                           │
│                  │ ANSI stripping,  │                           │
│                  │ pipe safety      │                           │
│                  └──────────────────┘                           │
└─────────────────────────────────────────────────────────────────┘
         │
         │ also uses
         ▼
┌──────────────────────────────────────────────────────────────────┐
│                     orchestrate/ module                          │
│                                                                  │
│  ┌────────────┐  ┌──────────────────┐  ┌──────────────────┐      │
│  │ config.rs  │  │ advisor_prompt.rs│  │ runner_prompts.rs│      │
│  │            │  │                  │  │                  │      │
│  │ TeamConfig │  │ Opus system      │  │ Sonnet runner    │      │
│  │ struct     │  │ prompt builder   │  │ pool + dispatch  │      │
│  └─────┬──────┘  └─────────┬────────┘  └────────┬─────────┘      │
│        │                   │                    │                │
│        │         uses      │         uses       │                │
│        │                   ▼                    │                │
│        │       ┌─────────────────────┐          │                │
│        │       │ assets/advisor.txt  │          │                │
│        │       │ (prompt body res.)  │          │                │
│        │       └─────────────────────┘          │                │
│        │                                        │                │
│        └──────────────┬─────────────────────────┘                │
│                       ▼                                          │
│              ┌──────────────────────┐                            │
│              │ verify_dispatch.rs   │                            │
│              │ pipeline.rs          │                            │
│              └──────────────────────┘                            │
└──────────────────────────────────────────────────────────────────┘

         ┌──────────────────┐
         │ skill_asset.rs   │  ← bundled SKILL.md constant
         └──────────────────┘

┌──────────────────────────────────────────────────────────────────┐
│                 core feature-pack modules                        │
│                                                                  │
│  ┌──────────┐  ┌──────────┐  ┌──────────────┐  ┌──────────────┐  │
│  │ sarif.rs │  │presets.rs│  │ baseline.rs  │  │suppressions  │  │
│  │          │  │          │  │              │  │     .rs      │  │
│  │ SARIF    │  │ RulePack │  │ snapshot /   │  │ per-rule     │  │
│  │ 2.1.0    │  │ catalog  │  │ diff         │  │ drops + TTL  │  │
│  └────┬─────┘  └────┬─────┘  └──────┬───────┘  └──────┬───────┘  │
│       │             │               │                 │          │
│       ▼             ▼               ▼                 ▼          │
│              ┌──────────────────────────────┐                    │
│              │       pr_comment.rs          │                    │
│              │  GFM summary for PR body     │                    │
│              └──────────────────────────────┘                    │
└──────────────────────────────────────────────────────────────────┘
```

## Runtime flow (what happens when a user invokes `/advisor`)

```
Claude Code (Opus)
     │
     ├── 1. TeamDelete           ← clears stale team
     │
     ├── 2. TeamCreate            ← fresh team with advisor + runner pool
     │
     ├── 3. Bash: advisor plan <dir>    ← writes plan to stdout, SARIF to --sarif
     │        │
     │        └─→ main.rs: cmd_plan
     │               │
     │               ├─→ rank::score_file × N        (priority scores)
     │               ├─→ focus::create_focus_batches (batches of files)
     │               └─→ focus::format_batch_plan    (human-readable)
     │
     ├── 4. Agent(advisor)         ← spawn Opus advisor
     │        │
     │        └─→ orchestrate::build_advisor_prompt(config)
     │               │
     │               └─→ fills the embedded assets/advisor.txt with TeamConfig vars
     │
     ├── 5. Advisor does its own Glob/Grep/Read exploration
     │
     ├── 6. Advisor dispatches runners (SendMessage):
     │        orchestrate::build_runner_dispatch_messages
     │
     ├── 7. Runners work, ping progress, send findings
     │
     ├── 8. Advisor verifies findings (orchestrate::verify_dispatch)
     │
     └── 9. TeamDelete on shutdown
```

## Data contract at a glance

| Object         | Defined in                       | Purpose                              |
|----------------|----------------------------------|--------------------------------------|
| `TeamConfig`   | `config.rs`                      | immutable config for a single run    |
| `FocusTask`    | `focus.rs`                       | one file + priority + reasons        |
| `FocusBatch`   | `focus.rs`                       | group of FocusTasks for one runner   |
| `Finding`      | `models.rs`                      | parsed runner output row             |
| `InstallResult`| `install.rs`                     | nudge/skill write outcome + error    |
| `InstallAction`| `install.rs` (enum)              | installed / updated / unchanged / …  |
| `Status`       | `install.rs`                     | advisor install health snapshot      |

All are plain Rust structs and enums. `Finding` derives `serde` traits
because it crosses JSON boundaries (history, baselines, SARIF input).

## Design invariants

1. **No external API calls.** Everything runs inside Claude Code's own
   agent infrastructure. The `advisor` crate is a prompt builder and plan
   formatter; its only network call is the release version check (see
   `SECURITY.md`).
2. **Idempotent install.** `advisor install` can run repeatedly and always
   converges to the same `CLAUDE.md` and `SKILL.md` state. Sentinel
   markers in the nudge block make updates trivial.
3. **Atomic writes.** Whole-file writes go through `install::atomic_write`
   (CLAUDE.md, SKILL.md) or `fs::atomic_write_text` (baselines, SARIF): a
   temp file in the same directory, then a rename, so a partial file is
   never visible. Symlink targets are refused. (`history.jsonl` is
   append-only under an advisory lock.)
4. **Pure string prompt builders.** `build_*_prompt` functions take
   config structs in and return strings out. No I/O. Easy to unit-test.
5. **CLI subcommands return exit codes.** Every handler returns an
   `ExitCode` that `main()` returns; nothing calls `process::exit`
   mid-handler.
