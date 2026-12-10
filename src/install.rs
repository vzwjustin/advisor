//! Port of `advisor/install.py` — nudge + skill file install/uninstall/status.

use std::path::{Path, PathBuf};

use regex::Regex;
use std::sync::LazyLock;

use crate::orchestrate::agent_types::{
    ADVISOR_SUBAGENT_TYPE, DEPRECATED_SUBAGENT_TYPES, HARNESS_AGENT_TYPES, RUNNER_SUBAGENT_TYPE,
};
use crate::skill_asset::{skill_md, skill_md_update};

// ── constants ──────────────────────────────────────────────────────────────

pub const OPT_OUT_ENV: &str = "ADVISOR_NO_NUDGE";
pub const START_MARKER: &str = "<!-- advisor:nudge:start -->";
pub const END_MARKER: &str = "<!-- advisor:nudge:end -->";

pub const SKILL_DIR_NAME: &str = "advisor";
pub const SKILL_FILE_NAME: &str = "SKILL.md";
pub const UPDATE_SKILL_DIR_NAME: &str = "advisor-update";
pub const CODEX_SKILLS_DIR_NAME: &str = ".agents";
pub const CODEX_SKILLS_SUBDIR: &str = "skills";

const CLAUDE_MD_MAX_BYTES: usize = 1_048_576;
const SKILL_MD_MAX_BYTES: usize = 262_144;

static BADGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<!--\s*advisor:([^\s>]+)\s*-->").unwrap());
static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._+!\-]{1,64}$").unwrap());
#[allow(dead_code)]
static BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "{}.*?{}",
        regex::escape(START_MARKER),
        regex::escape(END_MARKER)
    ))
    .unwrap()
});

pub static NUDGE_BODY: &str = concat!(
    include_str!("assets/nudge_body.txt"),
    "\n",
    include_str!("assets/token_economy.txt"),
    "\nWhere your own instructions set the reply style or format, those take precedence over the prose and structure rules above.\n"
);

// ── types ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction {
    Installed,
    Updated,
    Unchanged,
    Removed,
    Absent,
    Skipped,
}

impl InstallAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::Removed => "removed",
            Self::Absent => "absent",
            Self::Skipped => "skipped",
        }
    }
}

impl std::fmt::Display for InstallAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub struct InstallResult {
    pub path: PathBuf,
    pub action: InstallAction,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct ComponentStatus {
    pub name: String,
    pub path: PathBuf,
    pub present: bool,
    pub current: bool,
}

#[derive(Debug)]
pub struct HarnessTypesStatus {
    pub ok: bool,
    pub issues: Vec<String>,
    pub expected: Vec<(&'static str, &'static str)>,
}

fn skill_uses_subagent_type(skill_text: &str, typ: &str) -> bool {
    skill_text.contains(&format!("subagent_type: \"{typ}\""))
        || skill_text.contains(&format!("subagent_type=\"{typ}\""))
}

/// Verify the installed skill references built-in harness subagent types only.
pub fn check_harness_agent_types(skill_text: &str) -> HarnessTypesStatus {
    let mut issues = Vec::new();
    for dep in DEPRECATED_SUBAGENT_TYPES {
        if skill_uses_subagent_type(skill_text, dep) {
            issues.push(format!(
                "deprecated subagent_type `{dep}` (use built-in types — run: advisor install)"
            ));
        }
    }
    if !skill_uses_subagent_type(skill_text, ADVISOR_SUBAGENT_TYPE) {
        issues.push(format!(
            "skill missing advisor subagent_type `{ADVISOR_SUBAGENT_TYPE}` (run: advisor install)"
        ));
    }
    if !skill_uses_subagent_type(skill_text, RUNNER_SUBAGENT_TYPE) {
        issues.push(format!(
            "skill missing runner subagent_type `{RUNNER_SUBAGENT_TYPE}` (run: advisor install)"
        ));
    }
    HarnessTypesStatus {
        ok: issues.is_empty(),
        issues,
        expected: HARNESS_AGENT_TYPES.to_vec(),
    }
}

#[derive(Debug)]
pub struct Status {
    pub nudge: ComponentStatus,
    pub skill: ComponentStatus,
    pub opt_out: bool,
    pub update_skill: Option<ComponentStatus>,
    pub codex_skill: Option<ComponentStatus>,
    pub harness_types: HarnessTypesStatus,
}

// ── badge / semver helpers ────────────────────────────────────────────────

pub fn parse_badge(text: &str) -> Option<String> {
    BADGE_RE
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

pub fn is_valid_version(v: &str) -> bool {
    VERSION_RE.is_match(v)
}

/// Parse a semver-ish string to `(major, minor, patch)` ints. Ignores pre/dev/local.
fn semver_tuple(v: &str) -> Option<(u64, u64, u64)> {
    // strip epoch (e.g. "1!2.3.4")
    let v = v.splitn(2, '!').last().unwrap_or(v);
    // strip pre/dev/local
    let v = v
        .split(['-', '+'])
        .next()
        .unwrap_or(v)
        .split(|c: char| c.is_alphabetic())
        .next()
        .unwrap_or(v)
        .trim_end_matches('.');
    let parts: Vec<&str> = v.splitn(3, '.').collect();
    if parts.is_empty() {
        return None;
    }
    let major: u64 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch: u64 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

fn semver_gt(a: (u64, u64, u64), b: (u64, u64, u64)) -> bool {
    a > b
}

pub fn is_semver_newer(installed: &str, bundled: &str) -> bool {
    match (semver_tuple(installed), semver_tuple(bundled)) {
        (Some(a), Some(b)) => semver_gt(a, b),
        _ => false,
    }
}

// ── file helpers ──────────────────────────────────────────────────────────

/// Fail when an existing parent path is a regular file. Windows often reports
/// ``child`` under a file-parent as missing; Unix returns ``NotADirectory``.
/// Rejecting the file-parent up front keeps install/uninstall errors consistent.
fn reject_parent_file(target: &Path) -> Result<(), std::io::Error> {
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    if parent.exists() && !parent.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            parent.display()
        )));
    }
    Ok(())
}

fn read_text_capped(path: &Path, max_bytes: usize) -> Result<String, std::io::Error> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;

    if let Ok(meta) = file.metadata() {
        if meta.len() > max_bytes as u64 {
            return Err(std::io::Error::other(format!(
                "file {} exceeds {max_bytes} byte cap — refusing to load",
                path.display()
            )));
        }
    }

    let mut data = Vec::new();
    (&file)
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > max_bytes {
        return Err(std::io::Error::other(format!(
            "file {} exceeds {max_bytes} byte cap — refusing to load",
            path.display()
        )));
    }
    let s = String::from_utf8_lossy(&data).into_owned();
    Ok(s.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Like [`read_text_capped`], but refuses a file that is not valid UTF-8
/// instead of replacing the bad bytes: this is the user's own `CLAUDE.md`, and
/// rewriting it must not silently corrupt it. Returns the text with line
/// endings normalised to `\n`, and whether every line ended in `\r\n` (so the
/// caller can write it back that way).
fn read_text_strict(path: &Path, max_bytes: usize) -> Result<(String, bool), std::io::Error> {
    let data = std::fs::read(path)?;
    if data.len() > max_bytes {
        return Err(std::io::Error::other(format!(
            "file {} exceeds {max_bytes} byte cap — refusing to load",
            path.display()
        )));
    }
    let s = String::from_utf8(data).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} is not valid UTF-8 — refusing to rewrite it",
                path.display()
            ),
        )
    })?;
    // Only a file whose every newline is CRLF is written back as CRLF.
    let crlf = s.contains("\r\n") && !s.replace("\r\n", "").contains('\n');
    Ok((s.replace("\r\n", "\n").replace('\r', "\n"), crlf))
}

/// Mode for every NEW file the installer writes (CLAUDE.md, SKILL.md files, the
/// update-check cache); an existing file keeps its own mode. Set with fchmod,
/// so the umask does not change it.
const INSTALLED_FILE_MODE: u32 = 0o644;

/// Error unless no existing component of `dir` (or above it) is a symlink.
/// Used on paths [`contain_in_home`] already resolved, so a symlink found here
/// was swapped in between the resolve and the write.
fn reject_symlinked_parents(dir: &Path) -> Result<(), std::io::Error> {
    for ancestor in dir.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        if ancestor.is_symlink() {
            return Err(std::io::Error::other(format!(
                "refusing to write through symlinked parent component: {}",
                ancestor.display()
            )));
        }
    }
    Ok(())
}

/// Write `text` to `target` atomically: same-directory temp file, fsync, then
/// rename.
///
/// - Refuses a symlink at `target`. With `reject_symlinked_parents`, also
///   refuses a symlink anywhere in the parent chain.
/// - Creates the temp file with `O_CREAT | O_EXCL` (and `O_NOFOLLOW` on Unix),
///   so a file or symlink planted at the temp name makes the write fail
///   instead of redirecting it.
/// - Creates the temp file with the mode of an existing `target` (so a `0600`
///   `CLAUDE.md` stays private), or [`INSTALLED_FILE_MODE`] for a new file, then
///   fchmods it to exactly that mode before the rename. If the filesystem
///   refuses chmod, the file keeps `mode & !umask`.
/// - The rename gives `target` a new inode, so a hard link to the old file is
///   not updated.
/// - Removes the temp file if any step before the rename fails.
fn atomic_write(
    target: &Path,
    text: &str,
    reject_symlinked_parent_dirs: bool,
) -> Result<(), std::io::Error> {
    use std::io::Write;

    if target.is_symlink() {
        return Err(std::io::Error::other(format!(
            "refusing to write through symlink: {}",
            target.display()
        )));
    }
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if reject_symlinked_parent_dirs {
        reject_symlinked_parents(dir)?;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(target)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(INSTALLED_FILE_MODE)
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Create with the final mode, so a refused fchmod below still leaves
        // `mode & !umask`.
        opts.custom_flags(libc::O_NOFOLLOW).mode(mode);
    }
    let mut fh = opts.open(&tmp)?;

    let written = (|| {
        fh.write_all(text.as_bytes())?;
        fh.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Exact mode regardless of umask. Best effort: FAT and some
            // container mounts refuse chmod; the create mode above applies then.
            let _ = fh.set_permissions(std::fs::Permissions::from_mode(mode));
        }
        drop(fh);
        std::fs::rename(&tmp, target)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    // Best effort: fsync the directory so the rename survives a power loss.
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Resolve `path` through every existing symlink. Components that do not
/// exist yet are appended as-is.
fn resolve_lenient(path: &Path) -> Result<PathBuf, std::io::Error> {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(mut resolved) => {
                for comp in missing.iter().rev() {
                    resolved.push(comp);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(e);
                };
                missing.push(name.to_os_string());
                if !cur.pop() || cur.as_os_str().is_empty() {
                    cur = PathBuf::from(".");
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Guard for writes to a default install path (one the user did not pass
/// explicitly). Refuses a symlink at `target`, resolves symlinked parent dirs,
/// and refuses the write if the resolved path is outside `home`. A dotfiles
/// manager that links `~/.claude` to `~/dotfiles/claude` still passes, because
/// the resolved path stays under `home`. Returns the resolved path, which is
/// the one to write.
fn contain_in(target: &Path, home: &Path, what: &str) -> Result<PathBuf, std::io::Error> {
    if target.is_symlink() {
        return Err(std::io::Error::other(format!(
            "refusing to install {what} through symlink: {}",
            target.display()
        )));
    }
    let resolved = resolve_lenient(target)?;
    let home = resolve_lenient(home)?;
    if !resolved.starts_with(&home) {
        return Err(std::io::Error::other(format!(
            "refusing to install {what} outside $HOME: {}",
            resolved.display()
        )));
    }
    Ok(resolved)
}

fn contain_in_home(target: &Path, what: &str) -> Result<PathBuf, std::io::Error> {
    contain_in(target, &dirs_home(), what)
}

/// Resolve the write target. An explicit path is used as given (tests and
/// power users target arbitrary files). A default path goes through
/// [`contain_in_home`]. The bool is whether to reject symlinked parent dirs at
/// write time.
fn install_target(
    explicit: Option<&Path>,
    default: fn() -> PathBuf,
    what: &str,
) -> Result<(PathBuf, bool), std::io::Error> {
    match explicit {
        Some(p) => Ok((p.to_path_buf(), false)),
        None => Ok((contain_in_home(&default(), what)?, true)),
    }
}

// ── nudge helpers ─────────────────────────────────────────────────────────

pub fn render_block(body: &str) -> String {
    format!("{}\n{}\n{}\n", START_MARKER, body.trim_end(), END_MARKER)
}

fn strip_all_blocks(text: &str) -> String {
    // Use a non-greedy dot-all regex to remove all sentinel blocks.
    // BLOCK_RE is DOTALL via (?s) flag — we rebuild with (?s) here.
    static BLOCK_DOTALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            "(?s){}.*?{}",
            regex::escape(START_MARKER),
            regex::escape(END_MARKER)
        ))
        .unwrap()
    });
    BLOCK_DOTALL.replace_all(text, "").into_owned()
}

/// Undo the `\r\n` -> `\n` normalisation of [`read_text_strict`] before a write,
/// so a Windows-edited file keeps its line endings. A lone `\r` is not kept.
fn restore_line_endings(text: String, crlf: bool) -> String {
    if crlf {
        text.replace('\n', "\r\n")
    } else {
        text
    }
}

/// Error unless the advisor markers in `text` strictly alternate START, END,
/// START, END, ... A stray marker would make the non-greedy block regex pair an
/// orphan START with the next block's END and delete the user's text between
/// them, so the file is refused before any rewrite.
fn check_marker_pairing(text: &str, path: &Path) -> Result<(), std::io::Error> {
    let mut markers: Vec<(usize, bool)> = text
        .match_indices(START_MARKER)
        .map(|(i, _)| (i, true))
        .chain(text.match_indices(END_MARKER).map(|(i, _)| (i, false)))
        .collect();
    markers.sort_unstable();
    let paired = markers.len() % 2 == 0
        && markers
            .iter()
            .enumerate()
            .all(|(n, (_, is_start))| *is_start == (n % 2 == 0));
    if paired {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "{} has an advisor start marker with no end marker, or an end marker with no start marker; remove the stray `{START_MARKER}` / `{END_MARKER}` line (and any old advisor text beside it) by hand, then re-run the command",
            path.display()
        ),
    ))
}

pub fn apply_nudge(existing: &str, body: &str) -> (String, InstallAction) {
    let block = render_block(body);
    let has_start = existing.contains(START_MARKER);
    let has_end = existing.contains(END_MARKER);
    if has_start && !has_end {
        let stripped = existing
            .split(START_MARKER)
            .next()
            .unwrap_or(existing)
            .trim();
        let updated = if stripped.is_empty() {
            block.clone()
        } else {
            format!("{stripped}\n\n{block}")
        };
        return (updated, InstallAction::Updated);
    }
    let has_block = has_start && has_end;
    if has_block {
        let stripped = strip_all_blocks(existing).trim().to_string();
        let updated = if stripped.is_empty() {
            block.clone()
        } else {
            format!("{stripped}\n\n{block}")
                .trim_start_matches('\n')
                .to_string()
        };
        if updated.trim() == existing.trim() {
            return (existing.to_string(), InstallAction::Unchanged);
        }
        return (updated, InstallAction::Updated);
    }
    if existing.trim().is_empty() {
        return (block, InstallAction::Installed);
    }
    let sep = if existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    (format!("{existing}{sep}{block}"), InstallAction::Installed)
}

pub fn remove_nudge(existing: &str) -> (String, InstallAction) {
    if !existing.contains(START_MARKER) && !existing.contains(END_MARKER) {
        return (existing.to_string(), InstallAction::Absent);
    }
    let stripped = strip_all_blocks(existing).trim().to_string();
    let cleaned = if stripped.is_empty() {
        String::new()
    } else {
        format!("{stripped}\n")
    };
    (cleaned, InstallAction::Removed)
}

// ── path defaults ─────────────────────────────────────────────────────────

pub fn default_claude_md() -> PathBuf {
    dirs_home().join(".claude").join("CLAUDE.md")
}

pub fn default_skills_root() -> PathBuf {
    dirs_home().join(".claude").join("skills")
}

pub fn default_skill_path() -> PathBuf {
    default_skills_root()
        .join(SKILL_DIR_NAME)
        .join(SKILL_FILE_NAME)
}

pub fn default_update_skill_path() -> PathBuf {
    default_skills_root()
        .join(UPDATE_SKILL_DIR_NAME)
        .join(SKILL_FILE_NAME)
}

pub fn update_skill_path_for(skill_path: Option<&Path>) -> PathBuf {
    match skill_path {
        None => default_update_skill_path(),
        Some(p) => {
            if p.file_name().map(|n| n == SKILL_FILE_NAME).unwrap_or(false)
                && p.parent()
                    .and_then(|d| d.file_name())
                    .map(|n| n == SKILL_DIR_NAME)
                    .unwrap_or(false)
            {
                p.parent()
                    .unwrap()
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join(UPDATE_SKILL_DIR_NAME)
                    .join(SKILL_FILE_NAME)
            } else {
                p.parent()
                    .unwrap_or(Path::new("."))
                    .join(UPDATE_SKILL_DIR_NAME)
                    .join(SKILL_FILE_NAME)
            }
        }
    }
}

pub fn default_codex_skills_root() -> PathBuf {
    dirs_home()
        .join(CODEX_SKILLS_DIR_NAME)
        .join(CODEX_SKILLS_SUBDIR)
}

fn dirs_home() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

// ── install / uninstall ───────────────────────────────────────────────────

pub fn install(path: Option<&Path>, body: &str) -> Result<InstallResult, std::io::Error> {
    let (target, strict) = install_target(path, default_claude_md, "nudge")?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (current, crlf) = match read_text_strict(&target, CLAUDE_MD_MAX_BYTES) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(e) => return Err(e),
    };
    check_marker_pairing(&current, &target)?;
    let (new_contents, action) = apply_nudge(&current, body);
    if action != InstallAction::Unchanged {
        atomic_write(&target, &restore_line_endings(new_contents, crlf), strict)?;
    }
    Ok(InstallResult {
        path: target,
        action,
        error: None,
    })
}

pub fn uninstall_nudge(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let (target, strict) = install_target(path, default_claude_md, "nudge")?;
    reject_parent_file(&target)?;
    let (current, crlf) = match read_text_strict(&target, CLAUDE_MD_MAX_BYTES) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InstallResult {
                path: target,
                action: InstallAction::Absent,
                error: None,
            });
        }
        Err(e) => return Err(e),
    };
    check_marker_pairing(&current, &target)?;
    let (new_contents, action) = remove_nudge(&current);
    if action != InstallAction::Absent {
        atomic_write(&target, &restore_line_endings(new_contents, crlf), strict)?;
    }
    Ok(InstallResult {
        path: target,
        action,
        error: None,
    })
}

fn install_file(
    target: &Path,
    body: &str,
    component_name: &str,
    strict: bool,
) -> Result<InstallResult, std::io::Error> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if target.exists() {
        let current = read_text_capped(target, SKILL_MD_MAX_BYTES).unwrap_or_default();
        if current.trim() == body.trim() {
            return Ok(InstallResult {
                path: target.to_path_buf(),
                action: InstallAction::Unchanged,
                error: None,
            });
        }
        let installed_v = parse_badge(&current);
        let bundled_v = parse_badge(body);
        if let (Some(iv), Some(bv)) = (installed_v.as_deref(), bundled_v.as_deref()) {
            if is_semver_newer(iv, bv) {
                eprintln!(
                    "warning: overwriting {component_name} v{iv} with bundled v{bv} (downgrade)"
                );
            }
        }
        atomic_write(target, body, strict)?;
        return Ok(InstallResult {
            path: target.to_path_buf(),
            action: InstallAction::Updated,
            error: None,
        });
    }
    atomic_write(target, body, strict)?;
    Ok(InstallResult {
        path: target.to_path_buf(),
        action: InstallAction::Installed,
        error: None,
    })
}

pub fn install_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let (target, strict) = install_target(path, default_skill_path, "skill")?;
    install_file(&target, &skill_md(), "SKILL.md", strict)
}

pub fn install_update_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let (target, strict) = install_target(path, default_update_skill_path, "update skill")?;
    install_file(
        &target,
        &skill_md_update(),
        "advisor-update SKILL.md",
        strict,
    )
}

pub fn default_codex_skill_path() -> PathBuf {
    default_codex_skills_root()
        .join(SKILL_DIR_NAME)
        .join(SKILL_FILE_NAME)
}

pub fn install_codex_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let (target, strict) = install_target(path, default_codex_skill_path, "Codex skill")?;
    install_file(&target, &skill_md(), "Codex SKILL.md", strict)
}

pub fn uninstall_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let target = path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_skill_path);
    reject_parent_file(&target)?;
    if !target.exists() {
        return Ok(InstallResult {
            path: target,
            action: InstallAction::Absent,
            error: None,
        });
    }
    std::fs::remove_file(&target)?;
    Ok(InstallResult {
        path: target,
        action: InstallAction::Removed,
        error: None,
    })
}

pub fn uninstall_update_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let target = path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_update_skill_path);
    reject_parent_file(&target)?;
    if !target.exists() {
        return Ok(InstallResult {
            path: target,
            action: InstallAction::Absent,
            error: None,
        });
    }
    std::fs::remove_file(&target)?;
    Ok(InstallResult {
        path: target,
        action: InstallAction::Removed,
        error: None,
    })
}

/// Remove the Codex skill that [`install_codex_skill`] writes.
pub fn uninstall_codex_skill(path: Option<&Path>) -> Result<InstallResult, std::io::Error> {
    let target = path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_codex_skill_path);
    uninstall_skill(Some(&target))
}

// ── status ────────────────────────────────────────────────────────────────

/// Status of the Codex skill file at `path`; `None` when it is not installed
/// (it is only installed when `codex` is on PATH).
fn codex_skill_status(path: &Path, bundled: &str) -> Option<ComponentStatus> {
    path.exists().then(|| ComponentStatus {
        name: "codex_skill".to_string(),
        path: path.to_path_buf(),
        present: true,
        current: read_text_capped(path, SKILL_MD_MAX_BYTES)
            .is_ok_and(|text| text.trim() == bundled.trim()),
    })
}

pub fn get_installed_skill_version(path: Option<&Path>) -> Option<String> {
    let target = path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_skill_path);
    let text = read_text_capped(&target, SKILL_MD_MAX_BYTES).ok()?;
    parse_badge(&text)
}

pub fn get_status(
    nudge_path: Option<&Path>,
    skill_path: Option<&Path>,
    update_skill_path: Option<&Path>,
) -> Status {
    let nudge_target = nudge_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_claude_md);
    let skill_target = skill_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_skill_path);
    let update_skill_target = update_skill_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| update_skill_path_for(skill_path));

    let expected_block = render_block(NUDGE_BODY);

    let (nudge_present, nudge_current) = if nudge_target.exists() {
        match read_text_capped(&nudge_target, CLAUDE_MD_MAX_BYTES) {
            Ok(text) => {
                let present = text.contains(START_MARKER) && text.contains(END_MARKER);
                let current = present && text.contains(expected_block.trim());
                (present, current)
            }
            Err(_) => (false, false),
        }
    } else {
        (false, false)
    };

    let bundled_skill = skill_md();
    let (skill_present, skill_current) = if skill_target.exists() {
        match read_text_capped(&skill_target, SKILL_MD_MAX_BYTES) {
            Ok(text) => {
                let present = true;
                let current = text.trim() == bundled_skill.trim();
                (present, current)
            }
            Err(_) => (true, false),
        }
    } else {
        (false, false)
    };

    let bundled_update = skill_md_update();
    let update_status = if update_skill_target.exists() {
        match read_text_capped(&update_skill_target, SKILL_MD_MAX_BYTES) {
            Ok(text) => Some(ComponentStatus {
                name: "update_skill".to_string(),
                path: update_skill_target,
                present: true,
                current: text.trim() == bundled_update.trim(),
            }),
            Err(_) => Some(ComponentStatus {
                name: "update_skill".to_string(),
                path: update_skill_target,
                present: true,
                current: false,
            }),
        }
    } else {
        None
    };

    let opt_out = std::env::var(OPT_OUT_ENV)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);

    let harness_types = if skill_target.exists() {
        read_text_capped(&skill_target, SKILL_MD_MAX_BYTES)
            .map(|text| check_harness_agent_types(&text))
            .unwrap_or_else(|_| HarnessTypesStatus {
                ok: false,
                issues: vec!["could not read skill file for harness type check".to_string()],
                expected: HARNESS_AGENT_TYPES.to_vec(),
            })
    } else {
        HarnessTypesStatus {
            ok: false,
            issues: vec!["skill not installed — cannot verify harness agent types".to_string()],
            expected: HARNESS_AGENT_TYPES.to_vec(),
        }
    };

    Status {
        nudge: ComponentStatus {
            name: "nudge".to_string(),
            path: nudge_target,
            present: nudge_present,
            current: nudge_current,
        },
        skill: ComponentStatus {
            name: "skill".to_string(),
            path: skill_target,
            present: skill_present,
            current: skill_current,
        },
        opt_out,
        update_skill: update_status,
        codex_skill: codex_skill_status(&default_codex_skill_path(), &bundled_skill),
        harness_types,
    }
}

#[cfg(test)]
mod harness_types_tests {
    use super::*;

    #[test]
    fn bundled_skill_uses_builtin_types_only() {
        let bundled = skill_md();
        let check = check_harness_agent_types(&bundled);
        assert!(check.ok, "issues: {:?}", check.issues);
        assert!(skill_uses_subagent_type(&bundled, ADVISOR_SUBAGENT_TYPE));
        assert!(skill_uses_subagent_type(&bundled, RUNNER_SUBAGENT_TYPE));
        assert!(!skill_uses_subagent_type(&bundled, "advisor-executor"));
        assert!(!skill_uses_subagent_type(&bundled, "code-review"));
    }

    #[test]
    fn deprecated_spawn_types_flagged() {
        let bad = r#"subagent_type: "advisor-executor""#;
        let check = check_harness_agent_types(bad);
        assert!(!check.ok);
        assert!(check.issues.iter().any(|i| i.contains("advisor-executor")));
    }

    #[test]
    fn prose_mention_of_deprecated_type_is_ok() {
        let prose = r#"custom types like `advisor-executor` are not guaranteed
subagent_type: "generalPurpose"
subagent_type: "generalPurpose""#;
        let check = check_harness_agent_types(prose);
        assert!(check.ok, "issues: {:?}", check.issues);
    }
}

// ── changelog ─────────────────────────────────────────────────────────────

/// advisor's own CHANGELOG, embedded at build time. It is never read from the
/// current directory or the executable's directory: `advisor changelog` run
/// inside another project must not print that project's file.
static BUNDLED_CHANGELOG: &str = include_str!("../CHANGELOG.md");

static SECTION_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^## \[([^\]]+)\]([^\n]*)").unwrap());

/// Parse a CHANGELOG body into `(version, heading_rest, body)` tuples newest-first.
/// Skips `[Unreleased]`. When `since` is provided, only sections strictly newer.
/// Terminal escapes and control characters are stripped first, because `text`
/// may be the remote changelog.
pub fn parse_changelog_sections(text: &str, since: Option<&str>) -> Vec<(String, String, String)> {
    let text = crate::style::strip_ansi(text);
    let text = text.as_str();
    // Collect (start_byte, version, heading_rest) for every ## [X] header.
    let mut headers: Vec<(usize, String, String)> = Vec::new();
    for cap in SECTION_START_RE.captures_iter(text) {
        let m = cap.get(0).unwrap();
        let version = cap.get(1).unwrap().as_str().trim().to_string();
        let rest = cap.get(2).unwrap().as_str().trim_end().to_string();
        headers.push((m.end(), version, rest));
    }

    let mut sections = Vec::new();
    for (i, (end_of_header, version, rest)) in headers.iter().enumerate() {
        if version.to_lowercase() == "unreleased" {
            continue;
        }
        if let Some(s) = since {
            let cur = semver_tuple(version);
            let floor = semver_tuple(s);
            if let (Some(c), Some(f)) = (cur, floor) {
                if c <= f {
                    continue;
                }
            }
        }
        // body is from end_of_header to the start of the next header (or end of text)
        let body_end = headers
            .get(i + 1)
            .map(|(start, _, _)| {
                // find the ## back from the start of the match
                let before = &text[..*start];
                // the ## [line starts at the last newline before start
                before.rfind('\n').map(|p| p + 1).unwrap_or(0)
            })
            .unwrap_or(text.len());
        let body_start = if *end_of_header < text.len() && text.as_bytes()[*end_of_header] == b'\n'
        {
            end_of_header + 1
        } else {
            *end_of_header
        };
        let body = text
            .get(body_start..body_end)
            .unwrap_or("")
            .trim()
            .to_string();
        sections.push((version.clone(), rest.clone(), body));
    }
    sections
}

pub fn load_changelog_sections(since: Option<&str>) -> Vec<(String, String, String)> {
    parse_changelog_sections(BUNDLED_CHANGELOG, since)
}

pub fn load_release_notes(version: &str) -> Option<String> {
    let sections = parse_changelog_sections(BUNDLED_CHANGELOG, None);
    sections
        .into_iter()
        .find(|(v, _, _)| v == version)
        .map(|(_, _, body)| body)
}

pub fn should_auto_nudge() -> bool {
    !std::env::var(OPT_OUT_ENV)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

pub fn codex_cli_available() -> bool {
    std::process::Command::new("codex")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn fetch_url_limited(url: &str, timeout_secs: u64, limit_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(timeout_secs)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent.get(url).call().ok()?;
    let reader = response.into_body().into_reader();
    let mut buf = Vec::new();
    reader.take(limit_bytes).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// GitHub repository that publishes advisor releases.
pub const RELEASE_REPO: &str = "vzwjustin/advisor";

/// Extract a version from a GitHub "latest release" payload: its `tag_name`
/// with any leading `v` stripped, or `None` if absent or malformed.
pub fn parse_release_version(payload: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(payload).ok()?;
    let tag = val.get("tag_name")?.as_str()?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    if is_valid_version(version) {
        Some(version.to_string())
    } else {
        None
    }
}

/// Latest published release version of advisor, from the GitHub releases API.
pub fn fetch_latest_release_version(timeout_secs: u64) -> Option<String> {
    let url = format!("https://api.github.com/repos/{RELEASE_REPO}/releases/latest");
    let bytes = fetch_url_limited(&url, timeout_secs, 1_048_576)?;
    parse_release_version(&bytes)
}

pub fn fetch_remote_changelog(url: &str, timeout_secs: u64) -> Option<String> {
    let bytes = fetch_url_limited(url, timeout_secs, 524_288)?;
    String::from_utf8(bytes).ok()
}

pub fn update_check_cache_path() -> PathBuf {
    dirs_home()
        .join(".claude")
        .join(".advisor")
        .join("update-check.json")
}

pub fn invalidate_update_check_cache(cache_path: Option<&Path>) {
    let path = cache_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(update_check_cache_path);
    let _ = std::fs::remove_file(path);
}

pub fn check_for_update_cached(
    current: &str,
    ttl_seconds: u64,
    cache_path: Option<&Path>,
) -> Option<String> {
    check_for_update_with(current, ttl_seconds, cache_path, || {
        fetch_latest_release_version(5)
    })
}

/// [`check_for_update_cached`] with the release lookup injected. A failed lookup
/// is recorded as `attempted_at`, so the TTL throttles retries while offline too
/// instead of blocking every call on the fetch timeout.
fn check_for_update_with(
    current: &str,
    ttl_seconds: u64,
    cache_path: Option<&Path>,
    fetch: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let path = cache_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(update_check_cache_path);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut cached_latest: Option<String> = None;
    let mut cached_at: u64 = 0;
    let mut attempted_at: u64 = 0;

    if path.exists() {
        if let Ok(text) = read_text_capped(&path, 4096) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(latest_val) = val.get("latest").and_then(|v| v.as_str()) {
                    if is_valid_version(latest_val) {
                        cached_latest = Some(latest_val.to_string());
                    }
                }
                if let Some(checked_at_val) = val.get("checked_at").and_then(|v| v.as_u64()) {
                    cached_at = checked_at_val;
                }
                if let Some(attempted_at_val) = val.get("attempted_at").and_then(|v| v.as_u64()) {
                    attempted_at = attempted_at_val;
                }
            }
        }
    }

    let fresh = |t: u64| now.saturating_sub(t) < ttl_seconds;
    let latest = if (cached_latest.is_some() && fresh(cached_at)) || fresh(attempted_at) {
        cached_latest
    } else {
        let fetched = fetch();
        let payload = match &fetched {
            Some(ver) => serde_json::json!({ "latest": ver, "checked_at": now }),
            None => serde_json::json!({
                "latest": cached_latest,
                "checked_at": cached_at,
                "attempted_at": now
            }),
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = atomic_write(&path, &text, false);
        }
        fetched.or(cached_latest)
    };

    let lat = latest?;
    if is_semver_newer(&lat, current) {
        Some(lat)
    } else {
        None
    }
}

// ── parity tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_badge_basic() {
        assert_eq!(parse_badge("<!-- advisor:0.8.4 -->"), Some("0.8.4".into()));
        assert_eq!(parse_badge("no badge here"), None);
    }

    #[test]
    fn reject_parent_file_errors_when_parent_is_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let not_dir = tmp.path().join("not-dir");
        std::fs::write(&not_dir, "").unwrap();
        let child = not_dir.join("CLAUDE.md");
        let err = reject_parent_file(&child).unwrap_err();
        assert!(err.to_string().contains("is not a directory"));
    }

    #[test]
    fn contain_in_accepts_new_path_under_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let target = home.join(".claude").join("skills").join("SKILL.md");
        let resolved = contain_in(&target, &home, "skill").unwrap();
        assert!(resolved.starts_with(std::fs::canonicalize(&home).unwrap()));
        assert!(resolved.ends_with(".claude/skills/SKILL.md"));
    }

    #[test]
    fn contain_in_rejects_path_outside_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let elsewhere = tmp.path().join("elsewhere").join("CLAUDE.md");
        let err = contain_in(&elsewhere, &home, "nudge").unwrap_err();
        assert!(err.to_string().contains("outside $HOME"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn contain_in_follows_symlinked_dirs_and_checks_the_real_location() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("dotfiles/claude")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();

        // Dotfiles manager: ~/.claude -> ~/dotfiles/claude stays under $HOME.
        symlink(home.join("dotfiles/claude"), home.join(".claude")).unwrap();
        let ok = contain_in(&home.join(".claude/CLAUDE.md"), &home, "nudge").unwrap();
        assert!(
            ok.ends_with("dotfiles/claude/CLAUDE.md"),
            "{}",
            ok.display()
        );

        // Hostile: ~/.agents -> a directory outside $HOME.
        symlink(&outside, home.join(".agents")).unwrap();
        let err = contain_in(&home.join(".agents/SKILL.md"), &home, "skill").unwrap_err();
        assert!(err.to_string().contains("outside $HOME"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn contain_in_rejects_symlinked_leaf() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        let real = home.join("real.md");
        std::fs::write(&real, "x").unwrap();
        let link = home.join("CLAUDE.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = contain_in(&link, &home, "nudge").unwrap_err();
        assert!(err.to_string().contains("through symlink"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_existing_mode_sets_0644_on_new_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("SKILL.md");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        // An existing owner-only file must not become world-readable.
        atomic_write(&target, "new", false).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(mode_of(&target), 0o600);

        // A new file gets INSTALLED_FILE_MODE whatever the umask.
        let fresh = tmp.path().join("fresh.md");
        atomic_write(&fresh, "x", false).unwrap();
        assert_eq!(mode_of(&fresh), 0o644);
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_refuses_symlinks() {
        use std::os::unix::fs::symlink;
        // Canonical root so the strict check only sees the links made here
        // (macOS temp dirs sit under the /var -> /private/var symlink).
        let tmp = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let real_dir = root.join("real");
        std::fs::create_dir(&real_dir).unwrap();

        // Leaf symlink: refused in both modes, and the link target is untouched.
        let victim = root.join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let leaf = real_dir.join("CLAUDE.md");
        symlink(&victim, &leaf).unwrap();
        assert!(atomic_write(&leaf, "pwned", false).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

        // Symlinked parent: refused only in strict mode.
        let linked_dir = root.join("linked");
        symlink(&real_dir, &linked_dir).unwrap();
        let via_link = linked_dir.join("SKILL.md");
        let err = atomic_write(&via_link, "x", true).unwrap_err();
        assert!(err.to_string().contains("symlinked parent"), "{err}");
        atomic_write(&via_link, "x", false).unwrap();
        atomic_write(&real_dir.join("OTHER.md"), "y", true).unwrap();
    }

    #[test]
    fn uninstall_errors_when_parent_is_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let not_dir = tmp.path().join("not-dir");
        std::fs::write(&not_dir, "").unwrap();
        assert!(uninstall_nudge(Some(&not_dir.join("CLAUDE.md"))).is_err());
        assert!(uninstall_skill(Some(&not_dir.join("SKILL.md"))).is_err());
    }

    #[test]
    fn semver_newer() {
        assert!(is_semver_newer("1.0.0", "0.9.9"));
        assert!(!is_semver_newer("0.8.0", "0.8.4"));
        assert!(!is_semver_newer("0.8.4", "0.8.4"));
    }

    #[test]
    fn apply_nudge_repairs_partial_start_marker() {
        let partial = format!("preamble\n{START_MARKER}\norphaned");
        let (contents, action) = apply_nudge(&partial, NUDGE_BODY);
        assert_eq!(action, InstallAction::Updated);
        assert!(contents.contains(END_MARKER));
        assert_eq!(contents.matches(START_MARKER).count(), 1);
    }

    #[test]
    fn apply_nudge_roundtrip() {
        let (contents, action) = apply_nudge("", NUDGE_BODY);
        assert_eq!(action, InstallAction::Installed);
        assert!(contents.contains(START_MARKER));
        assert!(contents.contains(END_MARKER));

        let (contents2, action2) = apply_nudge(&contents, NUDGE_BODY);
        assert_eq!(action2, InstallAction::Unchanged);
        assert_eq!(contents2, contents);
    }

    #[test]
    fn remove_nudge_absent() {
        let (out, action) = remove_nudge("nothing here");
        assert_eq!(action, InstallAction::Absent);
        assert_eq!(out, "nothing here");
    }

    #[test]
    fn remove_nudge_present() {
        let (with_block, _) = apply_nudge("preamble\n", NUDGE_BODY);
        let (removed, action) = remove_nudge(&with_block);
        assert_eq!(action, InstallAction::Removed);
        assert!(!removed.contains(START_MARKER));
        assert!(removed.contains("preamble"));
    }

    #[test]
    fn install_parity_json() {
        use std::collections::HashMap;
        let raw = std::fs::read_to_string("tests/parity/install.json").unwrap();
        let v: HashMap<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["OPT_OUT_ENV"], OPT_OUT_ENV);
        assert_eq!(v["START_MARKER"], START_MARKER);
        assert_eq!(v["END_MARKER"], END_MARKER);

        // badge present
        let badge_text = format!("<!-- advisor:{} -->", v["badge_present"].as_str().unwrap());
        let got = parse_badge(&badge_text);
        assert_eq!(got.as_deref(), v["badge_present"].as_str());

        // badge absent
        assert_eq!(parse_badge("no badge"), None);

        // semver_gt true/false
        let gt_true = v["semver_gt_true"].as_bool().unwrap();
        let gt_false = v["semver_gt_false"].as_bool().unwrap();
        assert_eq!(
            semver_gt(
                semver_tuple("1.0.0").unwrap(),
                semver_tuple("0.9.9").unwrap()
            ),
            gt_true
        );
        assert_eq!(
            semver_gt(
                semver_tuple("0.8.0").unwrap(),
                semver_tuple("1.0.0").unwrap()
            ),
            gt_false
        );

        // newer_true / newer_false
        assert_eq!(
            is_semver_newer("1.0.0", "0.9.9"),
            v["newer_true"].as_bool().unwrap()
        );
        assert_eq!(
            is_semver_newer("0.8.0", "1.0.0"),
            v["newer_false"].as_bool().unwrap()
        );

        // GitHub release payload -> version
        assert_eq!(
            parse_release_version(br#"{"tag_name":"v0.8.7"}"#).as_deref(),
            Some("0.8.7")
        );
        assert_eq!(
            parse_release_version(br#"{"tag_name":"0.9.0"}"#).as_deref(),
            Some("0.9.0")
        );
        assert_eq!(
            parse_release_version(br#"{"tag_name":"v0.8.7; rm -rf"}"#),
            None
        );
        assert_eq!(parse_release_version(br#"{"name":"no tag"}"#), None);
        assert_eq!(parse_release_version(b"not json"), None);

        // valid / invalid version strings
        assert_eq!(is_valid_version("0.8.4"), v["valid_ver"].as_bool().unwrap());
        assert_eq!(
            is_valid_version("\x1b[31m0.8.4\x1b[0m"),
            v["invalid_ver_escape"].as_bool().unwrap()
        );

        // render_block markers
        let block = render_block(NUDGE_BODY);
        assert_eq!(
            block.starts_with(START_MARKER),
            v["render_block_starts"].as_bool().unwrap()
        );
        assert!(block.contains(END_MARKER));

        // apply_nudge: install on empty
        let (contents, action) = apply_nudge("", NUDGE_BODY);
        assert_eq!(action.as_str(), v["apply_empty_action"].as_str().unwrap());
        assert_eq!(
            contents.contains(START_MARKER) && contents.contains(END_MARKER),
            v["apply_empty_has_markers"].as_bool().unwrap()
        );
    }

    #[test]
    fn test_update_check_cache() {
        let temp_dir =
            std::env::temp_dir().join(format!("advisor_update_check_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let cache_file = temp_dir.join("update-check.json");

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mock_cache = serde_json::json!({
            "latest": "0.8.8",
            "checked_at": now
        });
        std::fs::write(&cache_file, serde_json::to_string(&mock_cache).unwrap()).unwrap();

        let res = check_for_update_cached("0.8.7", 86400, Some(&cache_file));
        assert_eq!(res, Some("0.8.8".to_string()));

        let res = check_for_update_cached("0.8.8", 86400, Some(&cache_file));
        assert_eq!(res, None);

        invalidate_update_check_cache(Some(&cache_file));
        assert!(!cache_file.exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

#[cfg(test)]
mod claude_md_safety_tests {
    use super::*;

    #[test]
    fn install_refuses_orphan_start_marker_and_leaves_file_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let original = format!("mine\n{START_MARKER}\nold body\n\nmy notes after\n");
        std::fs::write(&p, &original).unwrap();
        let err = install(Some(&p), "body").unwrap_err();
        assert!(err.to_string().contains("no end marker"), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn install_refuses_complete_block_followed_by_orphan_start_and_keeps_user_text() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let original =
            format!("P\n{START_MARKER}\nold\n{END_MARKER}\nnotes\n{START_MARKER}\nmine\n");
        std::fs::write(&p, &original).unwrap();
        // Run twice: the second run used to pair the orphan START with the new
        // block's END and delete `mine`.
        for _ in 0..2 {
            let err = install(Some(&p), "body").unwrap_err();
            assert!(err.to_string().contains("no end marker"), "{err}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        }
    }

    #[test]
    fn install_refuses_end_marker_before_start_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        for original in [
            format!("a\n{END_MARKER}\nb\n{START_MARKER}\nmine\n{END_MARKER}\n"),
            format!("a\n{END_MARKER}\nmine\n"),
            format!("{START_MARKER}\nx\n{START_MARKER}\ny\n{END_MARKER}\n"),
        ] {
            std::fs::write(&p, &original).unwrap();
            let err = install(Some(&p), "body").unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        }
    }

    #[test]
    fn install_still_replaces_two_well_formed_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let block = format!("{START_MARKER}\nold\n{END_MARKER}\n");
        std::fs::write(&p, format!("{block}mine\n{block}")).unwrap();
        install(Some(&p), "body").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out.matches(START_MARKER).count(), 1);
        assert!(out.contains("mine") && out.contains("body"), "{out}");
    }

    #[test]
    fn uninstall_refuses_orphan_marker_and_leaves_file_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        for original in [
            format!("P\n{START_MARKER}\nold\n{END_MARKER}\nnotes\n{START_MARKER}\nmine\n"),
            format!("a\n{END_MARKER}\nb\n{START_MARKER}\nmine\n{END_MARKER}\n"),
            format!("mine\n{START_MARKER}\nold\n"),
        ] {
            std::fs::write(&p, &original).unwrap();
            let err = uninstall_nudge(Some(&p)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        }
    }

    #[test]
    fn install_and_uninstall_keep_crlf_line_endings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        std::fs::write(&p, "line one\r\nline two\r\n").unwrap();

        install(Some(&p), "body").unwrap();
        let installed = std::fs::read(&p).unwrap();
        let text = String::from_utf8(installed).unwrap();
        assert!(text.starts_with("line one\r\nline two\r\n"), "{text:?}");
        assert!(text.contains(START_MARKER));
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "bare LF in CRLF file: {text:?}"
        );

        // A second install changes nothing.
        assert_eq!(
            install(Some(&p), "body").unwrap().action,
            InstallAction::Unchanged
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);

        uninstall_nudge(Some(&p)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "line one\r\nline two\r\n"
        );
    }

    #[test]
    fn install_leaves_lf_files_with_lf_endings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        std::fs::write(&p, "line one\n").unwrap();
        install(Some(&p), "body").unwrap();
        assert!(!std::fs::read_to_string(&p).unwrap().contains('\r'));

        // Mostly-LF file with one pasted CRLF line: not converted to CRLF.
        std::fs::write(&p, "a\nb\r\nc\nd\n").unwrap();
        install(Some(&p), "body").unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.starts_with("a\nb\nc\nd\n"), "{out:?}");
        assert!(!out.contains('\r'), "{out:?}");
    }

    #[cfg(unix)]
    #[test]
    fn install_keeps_the_mode_of_an_existing_claude_md() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        std::fs::write(&p, "private notes\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        install(Some(&p), "body").unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn failed_update_check_is_throttled_by_the_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("sub").join("update-check.json");

        // Offline, nothing cached: one fetch, remembered as an attempt.
        let mut calls = 0;
        let res = check_for_update_with("0.8.7", 86400, Some(&cache), || {
            calls += 1;
            None
        });
        assert_eq!((res, calls), (None, 1));
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert!(saved["attempted_at"].as_u64().unwrap() > 0, "{saved}");

        // Still offline within the TTL: the fetch must not run again.
        let res = check_for_update_with("0.8.7", 86400, Some(&cache), || {
            panic!("fetched again inside the TTL")
        });
        assert_eq!(res, None);

        // An old attempt is retried, and a success is cached and returned.
        std::fs::write(&cache, r#"{"latest":null,"checked_at":0,"attempted_at":1}"#).unwrap();
        let res = check_for_update_with("0.8.7", 86400, Some(&cache), || Some("0.9.0".into()));
        assert_eq!(res, Some("0.9.0".to_string()));
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(saved["latest"], "0.9.0");
    }

    #[test]
    fn failed_update_check_keeps_the_last_known_latest() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("update-check.json");
        std::fs::write(&cache, r#"{"latest":"0.9.0","checked_at":1}"#).unwrap();
        let res = check_for_update_with("0.8.7", 86400, Some(&cache), || None);
        assert_eq!(res, Some("0.9.0".to_string()));
        let res = check_for_update_with("0.8.7", 86400, Some(&cache), || {
            panic!("fetched again inside the TTL")
        });
        assert_eq!(res, Some("0.9.0".to_string()));
    }

    #[test]
    fn uninstall_codex_skill_removes_the_file_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".agents/skills/advisor/SKILL.md");
        let bundled = skill_md();

        assert_eq!(
            uninstall_codex_skill(Some(&p)).unwrap().action,
            InstallAction::Absent
        );
        assert!(codex_skill_status(&p, &bundled).is_none());

        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "stale").unwrap();
        let st = codex_skill_status(&p, &bundled).unwrap();
        assert!(st.present && !st.current);
        std::fs::write(&p, &bundled).unwrap();
        assert!(codex_skill_status(&p, &bundled).unwrap().current);

        assert_eq!(
            uninstall_codex_skill(Some(&p)).unwrap().action,
            InstallAction::Removed
        );
        assert!(!p.exists());
        assert!(codex_skill_status(&p, &bundled).is_none());
    }

    #[test]
    fn changelog_text_is_sanitised_and_ignores_the_working_directory() {
        let hostile = "## [9.9.9] - x\n\x1b[2J\x1b]0;owned\x07fixed\rline\x1bPdcs\x1b\\ end\n";
        let sections = parse_changelog_sections(hostile, None);
        assert_eq!(sections.len(), 1);
        let body = &sections[0].2;
        assert!(
            !body.chars().any(|c| c.is_control() && c != '\n'),
            "{body:?}"
        );
        assert!(
            body.contains("fixedline") && body.contains("end"),
            "{body:?}"
        );

        // The bundled changelog is advisor's own, embedded: it has the first
        // release (fixed, so a version bump ahead of its notes cannot fail this).
        let notes = load_release_notes("0.1.0");
        assert!(notes.is_some_and(|n| !n.is_empty()));
    }

    #[test]
    fn install_and_uninstall_refuse_non_utf8_claude_md() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let bytes = b"caf\xe9 notes\n".to_vec();
        std::fs::write(&p, &bytes).unwrap();
        assert!(install(Some(&p), "body").is_err());
        assert!(uninstall_nudge(Some(&p)).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
    }
}
