//! Port of path/IO helpers from `advisor/_fs.py`.
//!
//! Includes [`normalize_path`] (batch/drift comparison key),
//! [`validate_file_types`] (reject path-traversal / absolute / NUL globs), and
//! the atomic-write and capped-read helpers.

use std::sync::atomic::{AtomicBool, Ordering};

/// Number of bytes scanned per file for keyword ranking (`CONTENT_SCAN_LIMIT`).
pub const CONTENT_SCAN_LIMIT: usize = 1024;

/// Error returned by [`validate_file_types`] — mirrors Python `ValueError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTypesError(pub String);

impl std::fmt::Display for FileTypesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FileTypesError {}

/// Reject path-traversal, NUL bytes, or absolute-path patterns in a
/// user-supplied `file_types` glob. Each comma-separated sub-pattern is
/// validated independently. Mirrors Python `validate_file_types`.
pub fn validate_file_types(pattern: &str) -> Result<(), FileTypesError> {
    for raw in pattern.split(',') {
        let piece = raw.trim();
        if piece.is_empty() {
            continue;
        }
        if piece.contains('\u{0000}') {
            return Err(FileTypesError(format!(
                "file_types pattern contains NUL byte: {piece:?}"
            )));
        }
        // A `..` segment delimited by either separator (single pass over both).
        let has_dotdot_segment = piece.split(['/', '\\']).any(|seg| seg == "..");
        let starts_absolute = piece.starts_with('/') || piece.starts_with('\\');
        // Leading Windows drive letter, e.g. `C:`.
        let drive_letter = {
            let bytes = piece.as_bytes();
            bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic()
        };
        if has_dotdot_segment || starts_absolute || drive_letter {
            return Err(FileTypesError(format!(
                "unsafe file_types pattern: {piece:?}"
            )));
        }
    }
    Ok(())
}

/// Normalize a file path for batch/drift-detection comparison.
///
/// Strips a leading BOM, surrounding whitespace, backticks, leading `./`,
/// converts backslashes to forward slashes, strips a trailing `:line[:col]`
/// suffix (capped at 2 iterations), and lexically collapses `..`/`.`. Does NOT
/// resolve symlinks, make the path absolute, or case-fold. Mirrors Python
/// `normalize_path`.
pub fn normalize_path(path: &str) -> String {
    // p = path.lstrip("﻿").strip().strip("`").strip().replace("\\", "/")
    // Chain the trims on the &str slice so only the final replace allocates.
    let mut p = path
        .trim_start_matches('\u{FEFF}')
        .trim()
        .trim_matches('`')
        .trim()
        .replace('\\', "/");

    // Strip all leading "./" segments.
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }

    // Strip a trailing :line[:col] suffix, capped at 2 iterations.
    for _ in 0..2 {
        if !p.contains(':') {
            break;
        }
        // rpartition(':') -> (head, sep, tail)
        match p.rsplit_once(':') {
            Some((head, tail))
                if !tail.is_empty()
                    && tail.bytes().all(|b| b.is_ascii_digit())
                    && !head.is_empty() =>
            {
                p = head.to_string();
            }
            _ => break,
        }
    }

    // Lexically collapse "..". and redundant "." — POSIX semantics.
    if !p.is_empty() && p != "." {
        let collapsed = posix_normpath(&p);
        p = if collapsed == "." {
            String::new()
        } else {
            collapsed
        };
    }
    p
}

/// Shared 10 MiB ceiling for the user-controlled `.advisor/` loaders
/// (baseline / checkpoint / suppressions), matching the Python constants.
pub const MAX_ADVISOR_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Error from [`read_text_capped`] — mirrors the Python exceptions the callers
/// distinguish (missing file, oversized, decode/IO failure).
#[derive(Debug)]
pub enum ReadCappedError {
    NotFound,
    TooLarge(u64),
    Io(std::io::Error),
    Utf8,
}

impl std::fmt::Display for ReadCappedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadCappedError::NotFound => write!(f, "file not found"),
            ReadCappedError::TooLarge(max) => {
                write!(f, "file size exceeds {max} bytes — refusing to load")
            }
            ReadCappedError::Io(e) => write!(f, "{e}"),
            ReadCappedError::Utf8 => write!(f, "invalid UTF-8"),
        }
    }
}

/// Read a text file with a hard byte cap (measured in bytes, not chars).
/// Strips a leading UTF-8 BOM (`utf-8-sig`). Mirrors `_fs.read_text_capped`.
/// Follows symlinks (paths may be user-supplied) but reads only a regular
/// file: a FIFO or device is refused without blocking.
pub fn read_text_capped(path: &std::path::Path, max_bytes: u64) -> Result<String, ReadCappedError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    nonblock(&mut opts);
    read_capped(opts.open(path), path, max_bytes)
}

/// [`read_text_capped`] for repo-controlled `.advisor` state files: also
/// refuses a symlink at the file itself or a symlinked `.advisor` directory.
pub fn read_state_text_capped(
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<String, ReadCappedError> {
    read_capped(open_read_nofollow(path), path, max_bytes)
}

fn read_capped(
    opened: std::io::Result<std::fs::File>,
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<String, ReadCappedError> {
    use std::io::Read as _;
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReadCappedError::NotFound);
        }
        Err(e) => return Err(ReadCappedError::Io(e)),
    };
    require_regular_file(&file, path).map_err(ReadCappedError::Io)?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(ReadCappedError::Io)?;
    if bytes.len() as u64 > max_bytes {
        return Err(ReadCappedError::TooLarge(max_bytes));
    }
    let s = String::from_utf8(bytes).map_err(|_| ReadCappedError::Utf8)?;
    Ok(s.strip_prefix('\u{FEFF}')
        .map(|r| r.to_string())
        .unwrap_or(s))
}

static LOCK_UNAVAILABLE_WARNED: AtomicBool = AtomicBool::new(false);

/// Whether an advisory-lock failure is tolerable (NFS, Windows CI temp dirs, etc.).
/// Mirrors Python `_lock_exclusive` continuing unlocked after `ENOLCK`/`ENOSYS`.
fn lock_error_tolerable(err: &std::io::Error) -> bool {
    if let Some(code) = err.raw_os_error() {
        #[cfg(windows)]
        {
            // ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED
            return matches!(code, 5 | 33 | 50);
        }
        #[cfg(unix)]
        {
            // EAGAIN/EWOULDBLOCK, ENOSYS, EOPNOTSUPP, ENOLCK, ENOTSUP (numbers differ per OS)
            return [
                libc::EAGAIN,
                libc::ENOSYS,
                libc::EOPNOTSUPP,
                libc::ENOLCK,
                libc::ENOTSUP,
            ]
            .contains(&code);
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = code;
        }
    }
    matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    )
}

fn warn_lock_unavailable(err: &std::io::Error) {
    if !LOCK_UNAVAILABLE_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("⚠ advisory file lock unavailable ({err}); continuing without lock");
    }
}

/// Exclusive advisory lock for append-heavy JSONL writers (history, live events).
/// Best-effort: tolerates platform/NFS lock failures with a one-shot stderr warning.
pub fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    match fs2::FileExt::lock_exclusive(file) {
        Ok(()) => Ok(()),
        Err(e) if lock_error_tolerable(&e) => {
            warn_lock_unavailable(&e);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Release an advisory lock acquired via [`lock_exclusive`].
pub fn unlock(file: &std::fs::File) -> std::io::Result<()> {
    match fs2::FileExt::unlock(file) {
        Ok(()) => Ok(()),
        Err(e) if lock_error_tolerable(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Refuse a symlinked `.advisor` directory (or `.advisor/<sub>`) so a
/// repository cannot point advisor's state files at somewhere else on disk.
/// Any other directory is left alone: user-chosen output paths may legitimately
/// sit under a symlink (`/tmp`, `/var` on macOS).
pub fn reject_symlinked_state_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let is_advisor = |p: &std::path::Path| p.file_name().is_some_and(|n| n == ".advisor");
    let candidates = match dir.parent() {
        Some(parent) if is_advisor(parent) => vec![dir, parent],
        _ if is_advisor(dir) => vec![dir],
        _ => Vec::new(),
    };
    for d in candidates {
        if d.is_symlink() {
            return Err(std::io::Error::other(format!(
                "refusing to use symlinked directory: {}",
                d.display()
            )));
        }
    }
    Ok(())
}

fn require_regular_file(file: &std::fs::File, path: &std::path::Path) -> std::io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "refusing to use non-regular file: {}",
            path.display()
        )))
    }
}

fn nofollow(opts: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: opening a planted FIFO must fail the regular-file check, not hang.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        let _ = opts;
    }
}

fn nonblock(opts: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        let _ = opts;
    }
}

/// Open `path` for appending (creating it and its parent directory), never
/// following a symlink at the final component or in a `.advisor` directory,
/// and only if the result is a regular file. State files live inside the
/// repository under review, so the repository is untrusted input.
pub fn open_append_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        // Check before creating: a planted `.advisor` symlink must not get
        // `<sub>` created in its target.
        reject_symlinked_state_dir(parent)?;
        std::fs::create_dir_all(parent)?;
    }
    if path.is_symlink() {
        return Err(std::io::Error::other(format!(
            "refusing to write through symlink: {}",
            path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).read(true); // read: Windows LockFileEx needs it
    nofollow(&mut opts);
    let file = opts.open(path)?;
    require_regular_file(&file, path)?;
    Ok(file)
}

/// Open `path` for reading without following a symlink, only if it is a
/// regular file (so a planted `/dev/zero` link cannot hang or exhaust memory).
pub fn open_read_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        reject_symlinked_state_dir(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    nofollow(&mut opts);
    let file = opts.open(path)?;
    require_regular_file(&file, path)?;
    Ok(file)
}

/// Atomically write `text` to `target` (temp file in the same directory, then
/// rename). Refuses to write through a symlink and fsyncs the temp file
/// before the rename.
pub fn atomic_write_text(target: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if target.is_symlink() {
        return Err(std::io::Error::other(format!(
            "refusing to write through symlink: {}",
            target.display()
        )));
    }
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    reject_symlinked_state_dir(parent)?;
    std::fs::create_dir_all(parent)?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        let mut fh = std::fs::File::create(&tmp)?;
        fh.write_all(text.as_bytes())?;
        fh.sync_all()?;
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Lexical POSIX path normalization, matching Python's `posixpath.normpath`
/// for the inputs `normalize_path` produces (no NUL, already forward-slashed).
pub(crate) fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    // Count leading slashes: POSIX normpath preserves exactly one leading
    // slash, or two (but not three+) per the standard.
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };

    let mut new_comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && new_comps.is_empty())
            || (!new_comps.is_empty() && new_comps.last() == Some(&".."))
        {
            new_comps.push(comp);
        } else if !new_comps.is_empty() {
            new_comps.pop();
        }
    }

    let mut result = new_comps.join("/");
    if initial_slashes > 0 {
        let prefix = "/".repeat(initial_slashes);
        result = format!("{prefix}{result}");
    }
    if result.is_empty() {
        ".".to_string()
    } else {
        result
    }
}

const INFER_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    "target",
    ".advisor",
    ".cursor",
    "vendor",
    "tests",
    "test",
    "__tests__",
];

const INFER_SOURCE_EXTS: &[&str] = &[
    "py", "rs", "go", "js", "ts", "tsx", "jsx", "java", "kt", "cs", "rb", "php", "swift", "cpp",
    "c",
];

/// When the caller left `file_types` at the `*.py` sentinel, infer a better
/// default from project manifests and dominant source extensions under `root`.
/// Returns `None` when the tree is empty or unreadable. Skips common
/// vendor/build dirs and test trees so legacy `tests/*.py` does not mask a
/// Rust/JS primary codebase.
pub fn infer_default_file_types(root: &std::path::Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    if !root.is_dir() {
        return None;
    }
    if root.join("Cargo.toml").is_file() {
        return Some("*.rs".to_string());
    }
    if root.join("package.json").is_file() {
        return Some("*.js,*.ts,*.tsx,*.jsx".to_string());
    }
    if root.join("go.mod").is_file() {
        return Some("*.go".to_string());
    }
    if root.join("pyproject.toml").is_file() || root.join("setup.py").is_file() {
        return Some("*.py".to_string());
    }
    let mut counts: std::collections::HashMap<&'static str, usize> =
        INFER_SOURCE_EXTS.iter().copied().map(|e| (e, 0)).collect();
    infer_count_extensions(&root, &mut counts);
    let total: usize = counts.values().sum();
    if total == 0 {
        return None;
    }

    let js = counts["js"] + counts["jsx"];
    let ts = counts["ts"] + counts["tsx"];
    let js_ecosystem = js + ts;
    if js_ecosystem > 0 {
        let max_other = counts
            .iter()
            .filter(|(ext, _)| !matches!(**ext, "js" | "jsx" | "ts" | "tsx"))
            .map(|(_, c)| *c)
            .max()
            .unwrap_or(0);
        if js_ecosystem >= max_other {
            let mut patterns = Vec::new();
            if js > 0 {
                patterns.push("*.js");
            }
            if ts > 0 {
                patterns.push("*.ts");
            }
            if counts["jsx"] > 0 {
                patterns.push("*.jsx");
            }
            if counts["tsx"] > 0 {
                patterns.push("*.tsx");
            }
            if patterns.is_empty() {
                patterns.push("*.js");
            }
            return Some(patterns.join(","));
        }
    }

    let (ext, count) = counts.iter().max_by_key(|(_, count)| *count)?;
    if *count == 0 {
        return None;
    }
    Some(format!("*.{ext}"))
}

fn infer_count_extensions(
    dir: &std::path::Path,
    counts: &mut std::collections::HashMap<&str, usize>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || INFER_SKIP_DIRS.contains(&name) {
                continue;
            }
            infer_count_extensions(&path, counts);
        } else if ft.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let ext_lower = ext.to_ascii_lowercase();
                if let Some(slot) = counts.get_mut(ext_lower.as_str()) {
                    *slot += 1;
                }
            }
        }
    }
}

/// Read up to `max_bytes` from the end of a file (for bounded JSONL tail scans).
pub fn read_tail_bytes(path: &std::path::Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    read_tail(path, max_bytes).map(|(buf, _)| buf)
}

/// [`read_tail_bytes`] plus whether the file was longer than `max_bytes`
/// (so the first line of the chunk may be partial).
pub fn read_tail(path: &std::path::Path, max_bytes: u64) -> std::io::Result<(Vec<u8>, bool)> {
    read_tail_from_file(&mut open_read_nofollow(path)?, max_bytes)
}

/// Tail read through an already-open handle (e.g. one holding the append lock;
/// a second handle would hit the lock on Windows). Size and truncation come
/// from this handle, so a concurrent append cannot skew them.
pub fn read_tail_from_file(
    file: &mut std::fs::File,
    max_bytes: u64,
) -> std::io::Result<(Vec<u8>, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok((Vec::new(), false));
    }
    let chunk = size.min(max_bytes);
    file.seek(SeekFrom::Start(size - chunk))?;
    let mut buf = vec![0u8; chunk as usize];
    file.read_exact(&mut buf)?;
    Ok((buf, size > max_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference table captured from the Python implementation.
    #[test]
    fn parity_fs_json() {
        use std::collections::HashMap;
        let raw = std::fs::read_to_string("tests/parity/fs.json").unwrap();
        let v: HashMap<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            CONTENT_SCAN_LIMIT,
            v["CONTENT_SCAN_LIMIT"].as_u64().unwrap() as usize
        );
        assert_eq!(
            normalize_path("foo/bar.py"),
            v["normalize_no_dot"].as_str().unwrap()
        );
        assert_eq!(
            normalize_path("./foo/bar.py"),
            v["normalize_dotslash"].as_str().unwrap()
        );
        assert_eq!(
            normalize_path("/abs/path.py"),
            v["normalize_abs_passthrough"].as_str().unwrap()
        );
        assert_eq!(
            validate_file_types("*.py").is_ok(),
            v["validate_ok_noerr"].as_bool().unwrap()
        );
        assert_eq!(
            validate_file_types("../evil").is_err(),
            v["validate_traversal_raises"].as_bool().unwrap()
        );
        assert_eq!(
            validate_file_types("/abs/path").is_err(),
            v["validate_absolute_raises"].as_bool().unwrap()
        );
    }

    #[test]
    fn normalize_path_reference_table() {
        let cases = [
            ("./foo.py", "foo.py"),
            ("foo.py:42", "foo.py"),
            ("foo.py:42:10", "foo.py"),
            ("src/../src/auth.py", "src/auth.py"),
            ("foo.py:42:43:44", "foo.py:42"),
            ("C:/Users/x", "C:/Users/x"),
            ("", ""),
            (".", "."),
            ("\u{FEFF}foo.py", "foo.py"),
            ("`a.py`", "a.py"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_path(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn atomic_write_rejects_symlink_target() {
        let dir = std::env::temp_dir().join(format!("advisor_fs_symlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("out.txt");
        let payload = dir.join("payload.txt");
        std::fs::write(&payload, "secret").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&payload, &target).unwrap();
            let err = atomic_write_text(&target, "overwrite").unwrap_err();
            assert!(err.to_string().contains("symlink"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_rejects_traversal_and_absolute() {
        assert!(validate_file_types("*.py").is_ok());
        assert!(validate_file_types("**/*.py").is_ok());
        assert!(validate_file_types("foo..bar.py").is_ok()); // not a standalone segment
        assert!(validate_file_types("*.py,../etc/*").is_err());
        assert!(validate_file_types("/abs/*.py").is_err());
        assert!(validate_file_types("C:/x.py").is_err());
        assert!(validate_file_types("a/../b").is_err());
    }

    #[test]
    fn lock_error_tolerable_permission_denied() {
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(lock_error_tolerable(&err));
    }

    #[cfg(unix)]
    #[test]
    fn lock_error_tolerable_uses_platform_errno() {
        for code in [
            libc::EAGAIN,
            libc::ENOSYS,
            libc::ENOLCK,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
        ] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(lock_error_tolerable(&err), "errno {code}");
        }
        // EDEADLK is 11 on macOS (== Linux EAGAIN) and must not be tolerated there.
        let err = std::io::Error::from_raw_os_error(libc::EDEADLK);
        assert!(!lock_error_tolerable(&err));
    }

    #[cfg(windows)]
    #[test]
    fn lock_error_tolerable_windows_access_denied_code() {
        let err = std::io::Error::from_raw_os_error(5);
        assert!(lock_error_tolerable(&err));
    }

    #[test]
    fn infer_default_file_types_detects_rust_and_js() {
        let dir = std::env::temp_dir().join(format!("advisor_infer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("tests/legacy.py"), "def test_x(): pass").unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(infer_default_file_types(&dir).as_deref(), Some("*.rs"));

        let js_dir = dir.join("jsproj");
        std::fs::create_dir_all(js_dir.join("src")).unwrap();
        std::fs::write(js_dir.join("package.json"), "{}\n").unwrap();
        std::fs::write(js_dir.join("src/index.js"), "export {}").unwrap();
        std::fs::write(js_dir.join("src/util.ts"), "export {}").unwrap();
        assert_eq!(
            infer_default_file_types(&js_dir).as_deref(),
            Some("*.js,*.ts,*.tsx,*.jsx")
        );

        let react_dir = dir.join("reactproj");
        std::fs::create_dir_all(react_dir.join("src")).unwrap();
        std::fs::write(react_dir.join("package.json"), "{}\n").unwrap();
        std::fs::write(react_dir.join("src/App.tsx"), "export {}").unwrap();
        assert_eq!(
            infer_default_file_types(&react_dir).as_deref(),
            Some("*.js,*.ts,*.tsx,*.jsx")
        );

        let upper_dir = dir.join("upper");
        std::fs::create_dir_all(upper_dir.join("src")).unwrap();
        std::fs::write(upper_dir.join("src/lib.RS"), "fn main() {}").unwrap();
        assert_eq!(
            infer_default_file_types(&upper_dir).as_deref(),
            Some("*.rs")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn infer_count_extensions_skips_symlink_loops() {
        let dir = std::env::temp_dir().join(format!("advisor_infer_loop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}").unwrap();
        use std::os::unix::fs::symlink;
        symlink(".", dir.join("loop")).unwrap();

        let mut counts: std::collections::HashMap<&str, usize> =
            INFER_SOURCE_EXTS.iter().copied().map(|e| (e, 0)).collect();
        infer_count_extensions(&dir, &mut counts);
        assert_eq!(counts["rs"], 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod symlink_tests {
    use super::*;

    #[test]
    fn append_refuses_symlinked_file_and_leaves_target_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, "keep\n").unwrap();
        let adv = tmp.path().join(".advisor");
        std::fs::create_dir_all(&adv).unwrap();
        std::os::unix::fs::symlink(&victim, adv.join("history.jsonl")).unwrap();
        assert!(open_append_nofollow(&adv.join("history.jsonl")).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n");
    }

    #[test]
    fn append_refuses_symlinked_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, tmp.path().join(".advisor")).unwrap();
        assert!(open_append_nofollow(&tmp.path().join(".advisor").join("h.jsonl")).is_err());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[test]
    fn append_refuses_symlinked_state_dir_without_creating_subdir() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, tmp.path().join(".advisor")).unwrap();
        let events = tmp
            .path()
            .join(".advisor")
            .join("live")
            .join("events.jsonl");
        assert!(open_append_nofollow(&events).is_err());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        let target = tmp.path().join(".advisor").join("live").join("out.txt");
        assert!(atomic_write_text(&target, "x").is_err());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[test]
    fn atomic_write_allows_symlinked_non_advisor_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        atomic_write_text(&link.join("out.sarif"), "ok").unwrap();
        assert_eq!(
            std::fs::read_to_string(real.join("out.sarif")).unwrap(),
            "ok"
        );
        assert!(open_read_nofollow(&link.join("out.sarif")).is_ok());
    }

    #[test]
    fn atomic_write_refuses_planted_advisor_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, tmp.path().join(".advisor")).unwrap();
        let err = atomic_write_text(&tmp.path().join(".advisor").join("b.jsonl"), "x").unwrap_err();
        assert!(err.to_string().contains("symlinked directory"));
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[test]
    fn read_text_capped_follows_symlinks_but_refuses_non_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("baseline.jsonl");
        std::fs::write(&real, "data\n").unwrap();
        let link = tmp.path().join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // User-supplied paths (--baseline, --pricing) may be symlinks.
        assert_eq!(read_text_capped(&link, 1024).unwrap(), "data\n");
        assert!(matches!(
            read_text_capped(&tmp.path().join("nope"), 1024),
            Err(ReadCappedError::NotFound)
        ));

        let zero = tmp.path().join("zero");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert!(matches!(
            read_text_capped(&zero, 1024),
            Err(ReadCappedError::Io(_))
        ));

        // A FIFO must be refused promptly, not block waiting for a writer.
        let fifo = tmp.path().join("fifo.jsonl");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send((
                read_text_capped(&fifo, 1024).is_err(),
                read_state_text_capped(&fifo, 1024).is_err(),
            ));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(10)),
            Ok((true, true))
        );
    }

    #[test]
    fn read_state_text_capped_refuses_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let adv = tmp.path().join(".advisor");
        std::fs::create_dir_all(&adv).unwrap();
        let secret = tmp.path().join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let link = adv.join("suppressions.jsonl");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(matches!(
            read_state_text_capped(&link, 1024),
            Err(ReadCappedError::Io(_))
        ));
        std::fs::write(adv.join("ok.jsonl"), "ok").unwrap();
        assert_eq!(
            read_state_text_capped(&adv.join("ok.jsonl"), 1024).unwrap(),
            "ok"
        );
        assert!(matches!(
            read_state_text_capped(&adv.join("nope.jsonl"), 1024),
            Err(ReadCappedError::NotFound)
        ));

        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("run-a.json"), "{}").unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&other, repo.join(".advisor")).unwrap();
        assert!(read_state_text_capped(&repo.join(".advisor").join("run-a.json"), 1024).is_err());
    }

    #[test]
    fn read_tail_reports_truncation_from_the_same_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        std::fs::write(&p, "abcdef").unwrap();
        assert_eq!(read_tail(&p, 4).unwrap(), (b"cdef".to_vec(), true));
        assert_eq!(read_tail(&p, 6).unwrap(), (b"abcdef".to_vec(), false));
    }

    #[test]
    fn read_refuses_symlink_and_non_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("events.jsonl");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        assert!(open_read_nofollow(&link).is_err());
        assert!(read_tail_bytes(&link, 1024).is_err());
        assert!(open_read_nofollow(std::path::Path::new("/dev/null")).is_err());
    }

    #[test]
    fn append_and_read_work_for_plain_files() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join(".advisor").join("history.jsonl");
        {
            use std::io::Write;
            open_append_nofollow(&p).unwrap().write_all(b"a\n").unwrap();
        }
        assert_eq!(read_tail_bytes(&p, 1024).unwrap(), b"a\n");
    }
}
