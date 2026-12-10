//! advisor — an Opus-led code-review-and-fix pipeline for Claude Code.
//!
//! This crate is the whole implementation: the `advisor` CLI binary is a thin
//! layer over these modules. Output formats (JSON, JSONL, SARIF, prompt text)
//! stay byte-compatible with files written by the earlier Python releases, so
//! existing `.advisor/` state keeps working; the golden files under
//! `tests/parity/` and `tests/snapshots/` pin that.

pub mod audit;
pub mod baseline;
pub mod checkpoint;
pub mod codex_skill;
pub mod config;
pub mod cost;
pub mod doctor;
pub mod fence;
pub mod focus;
pub mod fs;
pub mod git_scope;
pub mod history;
pub mod install;
pub mod jsonutil;
pub mod live;
pub mod models;
pub mod orchestrate;
pub mod pr_comment;
pub mod presets;
pub mod rank;
pub mod runner_budget;
pub mod sarif;
pub mod skill_asset;
pub mod style;
pub mod suppressions;
pub mod verify;
pub mod version;
pub mod web;

// Re-export the most-used items at the crate root, mirroring the curated
// surface of `advisor/__init__.py`.
pub use audit::{
    AuditCheckpoint, AuditReport, audit_to_dict, audit_transcript, format_audit_report,
};
pub use baseline::{
    BaselineDiff, BaselineEntry, diff_against_baseline, filter_against_baseline,
    findings_to_entries, read_baseline, write_baseline,
};
pub use checkpoint::{Checkpoint, checkpoint_path, list_checkpoints, load_checkpoint};
pub use codex_skill::{build_codex_runner_prompt, render_codex_skill_md};
pub use config::{
    DEFAULT_ADVISOR_MODEL, DEFAULT_RUNNER_MODEL, POOL_SIZE_CEILING, TeamConfig, TeamConfigInput,
    default_team_config, is_known_model, normalize_model_id,
};
pub use cost::{CostEstimate, estimate_cost, format_estimate, load_pricing};
pub use doctor::{Check, DoctorReport, HealthLevel, format_report, run_doctor};
pub use fence::{fence, sanitize_inline};
pub use focus::{
    FocusBatch, FocusTask, create_focus_batches, create_focus_tasks, format_batch_plan,
    format_dispatch_plan,
};
pub use fs::{CONTENT_SCAN_LIMIT, normalize_path, validate_file_types};
pub use git_scope::resolve_git_scope;
pub use history::{
    HistoryEntry, file_repeat_counts, file_repeat_scores, format_history_block, history_path,
    load_recent, load_recent_findings, new_run_id, summarize,
};
pub use install::{
    ComponentStatus, InstallAction, InstallResult, NUDGE_BODY, OPT_OUT_ENV, Status, apply_nudge,
    check_for_update_cached, get_installed_skill_version, get_status, install, install_skill,
    install_update_skill, invalidate_update_check_cache, parse_badge, uninstall_nudge,
    uninstall_skill,
};
pub use install::{HarnessTypesStatus, check_harness_agent_types};
pub use live::{
    LIVE_DIR_NAME, LIVE_FILE_NAME, LIVE_SCHEMA_VERSION, append_event, latest_seq, live_events_path,
    load_recent_events,
};
pub use models::{Finding, RankedFile, Severity};
pub use orchestrate::{
    ADVISOR_SUBAGENT_TYPE, EXPLORER_SUBAGENT_TYPE, HARNESS_AGENT_TYPES, RUNNER_SUBAGENT_TYPE,
    build_advisor_agent, build_coder_prompt, build_explorer_pool_agents, build_explorer_prompt,
    build_runner_pool_agents, render_pipeline,
};
pub use pr_comment::format_pr_comment;
pub use presets::{RulePack, get_preset, list_presets};
pub use rank::{
    language_for_path, load_advisorignore, rank_files, rank_files_with_base, rank_to_prompt,
};
pub use runner_budget::{BudgetStatus, RunnerBudget, ScopeAnchor, new_budget, update_budget};
pub use sarif::{
    SARIF_SCHEMA_URI, SARIF_VERSION, findings_to_sarif, level_for, synthesize_rule_id,
};
pub use skill_asset::{skill_md, skill_md_update, version_badge};
pub use style::strip_ansi;
pub use suppressions::{Suppression, apply_suppressions, load_suppressions};
pub use verify::{
    build_verify_prompt, format_findings_block, parse_findings_from_text, parse_findings_with_drift,
};
pub use version::resolve_version;
