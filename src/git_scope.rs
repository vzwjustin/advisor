//! Port of `advisor/git_scope.py` — limit a plan to git-changed files via
//! `--since REF` / `--staged` / `--branch REF`. Returns absolute paths of
//! existing files. Errors surface as `GitScopeError` (a `String` here).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex::Regex;
use std::sync::LazyLock;

const GIT_TIMEOUT_SECS: u64 = 30;
const GIT_MAX_STDOUT_BYTES: usize = 50 * 1024 * 1024;
const GIT_MAX_STDERR_BYTES: usize = 1024 * 1024;

static REF_ALLOWED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_./~^@{}\-]+$").expect("ref-allowed regex"));

/// Run `git <args>` in `cwd`, returning non-empty stdout lines. Mirrors `_run_git`.
fn run_git(cwd: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let stdout = run_git_bytes(cwd, args, &Overrides::default())?;
    let stdout = String::from_utf8_lossy(&stdout);
    Ok(stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect())
}

/// Run `git <args>` (which must include `-z`) and return the NUL-separated
/// entries as raw bytes. Without `-z`, git quotes non-ASCII names
/// (`"caf\303\251.py"`), which never match a file on disk.
fn run_git_z(cwd: &Path, args: &[&str]) -> Result<Vec<Vec<u8>>, String> {
    let overrides = filter_overrides(cwd)?;
    let stdout = run_git_bytes(cwd, args, &overrides)?;
    Ok(stdout
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| e.to_vec())
        .collect())
}

/// Repo-local config and `.gitattributes` come from the (untrusted) checkout
/// under review. Every call disables `core.fsmonitor` and hooks and never lazily
/// fetches (`GIT_NO_LAZY_FETCH`); the diff calls also blank every configured
/// filter command (see [`filter_overrides`]) and turn rename detection off,
/// which would otherwise fetch missing blobs from a partial clone's promisor
/// remote (a command the repo can name via `remote.*.url`, `core.sshCommand`...).
const GIT_HARDENING_ARGS: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
];

/// Extra `-c` arguments and environment for one git invocation.
#[derive(Default)]
struct Overrides {
    c_args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
}

fn git_command(args: &[&str], overrides: &Overrides) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(GIT_HARDENING_ARGS)
        .args(&overrides.c_args)
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .envs(overrides.env.iter().map(|(k, v)| (k, v)));
    cmd
}

fn os_from_bytes(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::OsStr::from_bytes(bytes).to_os_string()
    }
    // shortcut: a non-UTF-8 driver name is mangled on Windows; fine for UTF-8 configs.
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Overrides that disable every `filter.<driver>.clean` / `.process` command
/// (and `.required`, so a blanked LFS-style filter is not a fatal error):
/// comparing against the working tree hashes racily-clean files through the
/// clean filter, i.e. runs a command the repo names. Reading the config runs
/// nothing.
fn filter_overrides(cwd: &Path) -> Result<Overrides, String> {
    let names = run_git_bytes(
        cwd,
        &["config", "--list", "--name-only", "-z"],
        &Overrides::default(),
    )?;
    let keys: Vec<&[u8]> = names
        .split(|b| *b == 0)
        .filter(|k| {
            k.starts_with(b"filter.")
                && [&b".clean"[..], b".process", b".required"]
                    .iter()
                    .any(|suffix| k.ends_with(suffix))
        })
        .collect();
    Ok(build_overrides(
        &keys,
        std::env::var("GIT_CONFIG_COUNT").ok().as_deref(),
    ))
}

/// `-c key=value` works on every git, but splits at the first `=`, so a driver
/// whose name contains `=` goes through `GIT_CONFIG_KEY_n` (git >= 2.31)
/// instead, appended after any entries the caller already exports.
fn build_overrides(keys: &[&[u8]], existing_count: Option<&str>) -> Overrides {
    let mut overrides = Overrides::default();
    let start = existing_count
        .and_then(|c| c.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut n = start;
    for key in keys {
        let value = if key.ends_with(b".required") {
            "false"
        } else {
            ""
        };
        if key.contains(&b'=') {
            overrides
                .env
                .push((format!("GIT_CONFIG_KEY_{n}").into(), os_from_bytes(key)));
            overrides
                .env
                .push((format!("GIT_CONFIG_VALUE_{n}").into(), value.into()));
            n += 1;
        } else {
            let mut arg = os_from_bytes(key);
            arg.push("=");
            arg.push(value);
            overrides.c_args.extend(["-c".into(), arg]);
        }
    }
    if n > start {
        overrides
            .env
            .push(("GIT_CONFIG_COUNT".into(), n.to_string().into()));
    }
    overrides
}

fn run_git_bytes(cwd: &Path, args: &[&str], overrides: &Overrides) -> Result<Vec<u8>, String> {
    let mut child = match git_command(args, overrides)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(
                "git is not on PATH; --since/--staged/--branch require a git checkout".to_string(),
            );
        }
        Err(e) => return Err(format!("failed to invoke git: {e}")),
    };

    fn drain<R: std::io::Read + Send + 'static>(
        mut r: R,
    ) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            r.read_to_end(&mut buf)?;
            Ok(buf)
        })
    }

    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);

    // Poll for completion up to the timeout, then kill (hang protection).
    let deadline = Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {} timed out after {GIT_TIMEOUT_SECS}s",
                        args.join(" ")
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("failed to invoke git: {e}")),
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("failed to invoke git: {e}"))?;
    let stdout = stdout
        .map(|h| {
            h.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stdout reader panicked")))
        })
        .transpose()
        .map_err(|e| format!("failed to invoke git: {e}"))?
        .unwrap_or_default();
    let stderr = stderr
        .map(|h| {
            h.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stderr reader panicked")))
        })
        .transpose()
        .map_err(|e| format!("failed to invoke git: {e}"))?
        .unwrap_or_default();

    if stderr.len() > GIT_MAX_STDERR_BYTES {
        return Err(format!(
            "git {} produced more than {} MiB of stderr — refusing to load",
            args.join(" "),
            GIT_MAX_STDERR_BYTES / (1024 * 1024)
        ));
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let stderr = stderr.trim();
        let stderr = if stderr.is_empty() {
            "(no stderr)"
        } else {
            stderr
        };
        return Err(format!("git {} failed: {stderr}", args.join(" ")));
    }
    if stdout.len() > GIT_MAX_STDOUT_BYTES {
        return Err(format!(
            "git {} produced more than {} MiB of stdout — refusing to load",
            args.join(" "),
            GIT_MAX_STDOUT_BYTES / (1024 * 1024)
        ));
    }
    Ok(stdout)
}

fn repo_root(cwd: &Path) -> Result<PathBuf, String> {
    let lines = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    match lines.first() {
        Some(l) => Ok(PathBuf::from(l)),
        None => Err(format!("{} is not inside a git repository", cwd.display())),
    }
}

/// Convert repo-relative paths to absolute, keeping only existing files under
/// the repo root. Mirrors `_resolve_files`.
fn resolve_files(repo: &Path, rel_paths: &[Vec<u8>]) -> Vec<String> {
    let resolved_root = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut out = Vec::new();
    for rel in rel_paths {
        #[cfg(unix)]
        let rel = {
            use std::os::unix::ffi::OsStrExt;
            std::path::Path::new(std::ffi::OsStr::from_bytes(rel))
        };
        #[cfg(not(unix))]
        let rel = std::path::PathBuf::from(String::from_utf8_lossy(rel).into_owned());
        let p = repo.join(rel);
        if !p.is_file() {
            continue;
        }
        match p.canonicalize() {
            Ok(rp) if rp.starts_with(&resolved_root) => out.push(p.to_string_lossy().to_string()),
            _ => continue,
        }
    }
    out
}

/// Files changed between `ref` and the working tree. Mirrors `files_since`.
/// Plumbing `diff-index` neither refreshes nor writes the reviewed repo's index;
/// it may also list stat-dirty but unchanged files.
pub fn files_since(target: &Path, git_ref: &str) -> Result<Vec<String>, String> {
    let repo = repo_root(target)?;
    let lines = run_git_z(&repo, &["diff-index", "--name-only", "-z", git_ref, "--"])?;
    Ok(resolve_files(&repo, &lines))
}

/// Files currently staged. Mirrors `files_staged`.
pub fn files_staged(target: &Path) -> Result<Vec<String>, String> {
    let repo = repo_root(target)?;
    let lines = run_git_z(
        &repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            "--cached",
            "--",
        ],
    )?;
    Ok(resolve_files(&repo, &lines))
}

/// Files changed in the current branch vs `base_ref` (triple-dot). Mirrors `files_branch`.
pub fn files_branch(target: &Path, base_ref: &str) -> Result<Vec<String>, String> {
    let repo = repo_root(target)?;
    let spec = format!("{base_ref}...HEAD");
    let lines = run_git_z(
        &repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            &spec,
            "--",
        ],
    )?;
    Ok(resolve_files(&repo, &lines))
}

fn validate_ref(label: &str, value: &str) -> Result<(), String> {
    if value.starts_with('-') {
        return Err(format!(
            "{label} ref {value:?} cannot begin with '-'; git would parse it as an option, not a ref"
        ));
    }
    if !REF_ALLOWED.is_match(value) {
        return Err(format!(
            "{label} ref {value:?} contains characters outside [A-Za-z0-9_./~^@{{}}-]; reject to prevent option-injection"
        ));
    }
    if value.contains("..") {
        return Err(format!(
            "{label} ref {value:?} contains '..'; pass a single ref, not a revrange"
        ));
    }
    Ok(())
}

/// Resolve the active git-scope selector. Returns `Ok(None)` when no selector
/// is set (caller falls back to the full scan). Mirrors `resolve_git_scope`.
pub fn resolve_git_scope(
    target: &Path,
    since: Option<&str>,
    staged: bool,
    branch: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    let count = since.is_some() as u8 + staged as u8 + branch.is_some() as u8;
    if count > 1 {
        return Err("--since, --staged and --branch are mutually exclusive; pick one".to_string());
    }
    if let Some(v) = since {
        validate_ref("--since", v)?;
    }
    if let Some(v) = branch {
        validate_ref("--branch", v)?;
    }
    if let Some(v) = since {
        return Ok(Some(files_since(target, v)?));
    }
    if staged {
        return Ok(Some(files_staged(target)?));
    }
    if let Some(v) = branch {
        return Ok(Some(files_branch(target, v)?));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_git_scope_json() {
        use std::collections::HashMap;
        let raw = std::fs::read_to_string("tests/parity/git_scope.json").unwrap();
        let v: HashMap<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        let t = Path::new(".");
        // no scope returns None
        assert_eq!(
            resolve_git_scope(t, None, false, None).unwrap().is_none(),
            v["no_scope_returns_none"].as_bool().unwrap()
        );
        // mutual exclusion
        assert_eq!(
            resolve_git_scope(t, Some("main"), true, None).is_err(),
            v["mutual_excl_since_staged_raises"].as_bool().unwrap()
        );
        assert_eq!(
            resolve_git_scope(t, Some("main"), false, Some("origin/main")).is_err(),
            v["mutual_excl_since_branch_raises"].as_bool().unwrap()
        );
        assert_eq!(
            resolve_git_scope(t, None, true, Some("main")).is_err(),
            v["mutual_excl_staged_branch_raises"].as_bool().unwrap()
        );
    }

    #[test]
    fn ref_validation() {
        assert!(validate_ref("--since", "main").is_ok());
        assert!(validate_ref("--since", "HEAD~3").is_ok());
        assert!(validate_ref("--branch", "origin/main").is_ok());
        assert!(validate_ref("--since", "-p").is_err());
        assert!(validate_ref("--since", "main --output=/tmp/x").is_err());
        assert!(validate_ref("--branch", "HEAD..main").is_err());
    }

    #[test]
    fn mutually_exclusive() {
        let t = Path::new(".");
        assert!(resolve_git_scope(t, Some("main"), true, None).is_err());
        assert!(resolve_git_scope(t, None, false, None).unwrap().is_none());
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn git_runs_with_repo_config_hardening() {
        let cmd = git_command(&["diff", "--name-only"], &Overrides::default());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "diff",
                "--name-only"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_local_fsmonitor_command_is_not_executed() {
        use std::os::unix::fs::PermissionsExt;
        let git = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "."]);
        std::fs::write(repo.join("a.py"), "x=1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "a"]);
        std::fs::write(repo.join("b.py"), "y=1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "b"]);

        let marker = tmp.path().join("marker");
        let script = tmp.path().join("fsmonitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &repo,
            &["config", "core.fsmonitor", &script.to_string_lossy()],
        );

        let since = files_since(&repo, "HEAD~1").unwrap();
        assert_eq!(since.len(), 1, "{since:?}");
        assert!(!marker.exists(), "repo-local core.fsmonitor was executed");
    }

    #[test]
    fn build_overrides_appends_after_existing_config_env() {
        let keys: [&[u8]; 3] = [
            b"filter.evil.clean",
            b"filter.we=ird.process",
            b"filter.evil.required",
        ];
        let o = build_overrides(&keys, Some("2"));
        let c: Vec<_> = o.c_args.iter().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            c,
            [
                "-c",
                "filter.evil.clean=",
                "-c",
                "filter.evil.required=false"
            ]
        );
        let env: Vec<(String, String)> = o
            .env
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        assert_eq!(
            env,
            [
                ("GIT_CONFIG_KEY_2".into(), "filter.we=ird.process".into()),
                ("GIT_CONFIG_VALUE_2".into(), "".into()),
                ("GIT_CONFIG_COUNT".into(), "3".into()),
            ]
        );
        // Garbage counts are treated as 0; no `=` driver leaves the environment alone.
        let o = build_overrides(&keys, Some("junk"));
        assert_eq!(o.env[0].0, "GIT_CONFIG_KEY_0");
        assert_eq!(o.env[2], ("GIT_CONFIG_COUNT".into(), "1".into()));
        assert!(build_overrides(&keys[..1], Some("4")).env.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn partial_clone_rename_detection_does_not_run_promisor_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&src).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&src, &["init", "-q", "-b", "main", "."]);
        git(&src, &["config", "uploadpack.allowFilter", "true"]);
        let body: String = (1..=60).map(|i| format!("line {i}\n")).collect();
        std::fs::write(src.join("a.py"), &body).unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "one"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        // An inexact rename: detecting it needs the old blob, absent from the clone.
        git(&src, &["rm", "-q", "a.py"]);
        std::fs::write(src.join("b.py"), format!("{body}extra\n")).unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "two"]);
        let url = format!("file://{}", src.display());
        git(
            tmp.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "clone",
                "-q",
                "--filter=blob:none",
                &url,
                "clone",
            ],
        );
        let marker = tmp.path().join("marker");
        git(&clone, &["config", "protocol.ext.allow", "always"]);
        let ext = format!("ext::sh -c touch% {}", marker.display());
        git(&clone, &["config", "remote.origin.url", &ext]);

        let branch = files_branch(&clone, &base).unwrap();
        assert!(branch.iter().any(|p| p.ends_with("b.py")), "{branch:?}");
        assert!(
            !marker.exists(),
            "rename detection fetched from the promisor remote"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_local_clean_filter_is_not_executed_by_files_since() {
        use std::os::unix::fs::PermissionsExt;
        let git = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "."]);
        // Two drivers: a plain one and one whose name contains `=` (`-c` cannot reach it).
        std::fs::write(
            repo.join(".gitattributes"),
            "a.py filter=evil\nc.py filter=we=ird\n",
        )
        .unwrap();
        std::fs::write(repo.join("a.py"), "x=1\n").unwrap();
        std::fs::write(repo.join("c.py"), "z=1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "a"]);
        std::fs::write(repo.join("b.py"), "y=1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "b"]);

        let marker = tmp.path().join("marker");
        let script = tmp.path().join("filter.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script.to_string_lossy();
        git(&repo, &["config", "filter.evil.clean", &script]);
        git(&repo, &["config", "filter.evil.required", "true"]);
        git(&repo, &["config", "filter.we=ird.clean", &script]);
        // An index older than the files makes every entry racily clean, so git
        // re-hashes the working-tree files (through the clean filter) to compare.
        std::fs::OpenOptions::new()
            .write(true)
            .open(repo.join(".git/index"))
            .unwrap()
            .set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30),
            )
            .unwrap();

        let since = files_since(&repo, "HEAD~1").unwrap();
        assert!(since.iter().any(|p| p.ends_with("b.py")), "{since:?}");
        assert!(!marker.exists(), "repo-local clean filter was executed");
    }
}

#[cfg(all(test, unix))]
mod non_ascii_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn staged_and_since_keep_non_ascii_and_spaced_names() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        git(d, &["init", "-q", "."]);
        std::fs::write(d.join("base.py"), "x=1\n").unwrap();
        git(d, &["add", "."]);
        git(d, &["commit", "-q", "-m", "base"]);
        std::fs::write(d.join("café.py"), "y=1\n").unwrap();
        std::fs::write(d.join("with space.py"), "z=1\n").unwrap();
        git(d, &["add", "."]);
        let staged = files_staged(d).unwrap();
        assert_eq!(staged.len(), 2, "{staged:?}");
        assert!(staged.iter().any(|p| p.ends_with("café.py")));
        git(d, &["commit", "-q", "-m", "more"]);
        let since = files_since(d, "HEAD~1").unwrap();
        assert_eq!(since.len(), 2, "{since:?}");
    }
}
