//! Port of `advisor/sarif.py` — SARIF 2.1.0 emitter for advisor findings.
//!
//! Pure conversion: constants, [`synthesize_rule_id`], [`level_for`], the
//! `path:line[:col[:col]]` parser, control-character stripping, source-root
//! containment, and the full [`findings_to_sarif`] document builder.

use std::path::Path;

use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

use crate::models::Finding;

/// SARIF schema URI advertised in the emitted document (`SARIF_SCHEMA_URI`).
pub const SARIF_SCHEMA_URI: &str = "https://json.schemastore.org/sarif-2.1.0.json";

/// SARIF spec version (`SARIF_VERSION`).
pub const SARIF_VERSION: &str = "2.1.0";

/// advisor's own emitter schema version (`SCHEMA_VERSION`).
pub const SCHEMA_VERSION: &str = "1.0";

/// Default SARIF level when a severity is unrecognized (`_DEFAULT_LEVEL`).
pub const DEFAULT_LEVEL: &str = "warning";

/// Map an advisor severity string to a SARIF level. Mirrors `_level_for` /
/// `_LEVEL_MAP`: CRITICAL/HIGH -> error, MEDIUM -> warning, LOW -> note.
pub fn level_for(severity: &str) -> &'static str {
    match severity.trim().to_ascii_uppercase().as_str() {
        "CRITICAL" | "HIGH" => "error",
        "MEDIUM" => "warning",
        "LOW" => "note",
        _ => DEFAULT_LEVEL,
    }
}

/// Stable rule key for a finding that lacks one: `{prefix}/{severity-lower}/{slug}`
/// where `slug` is the first 16 hex chars of SHA-1(description). The severity is
/// lowercased so `CRITICAL`/`critical` collapse to one id; the slug depends only
/// on the description. Mirrors Python `synthesize_rule_id`.
pub fn synthesize_rule_id(severity: &str, description: &str, prefix: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(description.as_bytes());
    let digest = hasher.finalize();
    // First 16 hex chars (8 bytes). Convert the leading 8 bytes to a big-endian
    // u64 and format in one shot — byte-for-byte identical to per-byte `{:02x}`.
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    let slug = format!("{:016x}", u64::from_be_bytes(head));
    format!("{prefix}/{}/{slug}", severity.to_ascii_lowercase())
}

/// int32 max — upper clamp for SARIF region fields (`_SARIF_INT_MAX`).
const SARIF_INT_MAX: i64 = 2_147_483_647;

const BLOCK_KEEP: [u32; 3] = [0x09, 0x0A, 0x0D];
const INLINE_STRIP_EXTRA: [u32; 3] = [0x85, 0x2028, 0x2029];
const BIDI_CONTROLS: [u32; 12] = [
    0x202A, 0x202B, 0x202C, 0x202D, 0x202E, 0x2060, 0x200E, 0x200F, 0x2066, 0x2067, 0x2068, 0x2069,
];

/// Remove C0 controls (and DEL) that survive JSON but break consumers. With
/// `keep_block_whitespace`, tab/LF/CR are preserved; otherwise NEL/LS/PS are
/// also stripped. Bidi controls are always stripped. Mirrors `_strip_controls`.
pub(crate) fn strip_controls(text: &str, keep_block_whitespace: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    text.chars()
        .filter(|c| {
            let o = *c as u32;
            let printable =
                (o >= 0x20 && o != 0x7F) || (keep_block_whitespace && BLOCK_KEEP.contains(&o));
            let extra_ok = keep_block_whitespace || !INLINE_STRIP_EXTRA.contains(&o);
            printable && extra_ok && !BIDI_CONTROLS.contains(&o)
        })
        .collect()
}

/// Clip text to `limit` chars for the SARIF `shortDescription`, collapsing
/// whitespace runs first. Mirrors `_short_text`.
fn short_text(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return if collapsed.is_empty() {
            "advisor finding".to_string()
        } else {
            collapsed
        };
    }
    let clipped: String = collapsed.chars().take(limit - 1).collect();
    format!("{}\u{2026}", clipped.trim_end())
}

fn is_int_token(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) && s != "-"
}

/// `(path, line, start_col, end_col, end_line)` from [`parse_file_path`].
type FileLoc = (String, Option<i64>, Option<i64>, Option<i64>, Option<i64>);

/// A non-negative line number, with an optional GitHub-style `L` prefix.
fn line_num(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('L').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// An integer token, or an `L`-prefixed line number (`L42`).
fn is_line_token(s: &str) -> bool {
    is_int_token(s) || line_num(s).is_some()
}

fn parse_line_token(s: &str) -> Option<i64> {
    s.strip_prefix('L').unwrap_or(s).parse().ok()
}

/// Split `path:line[:col[:end_col]]` (or `path:N-M`, `path:L42`) into
/// `(path, line, start_col, end_col, end_line)`. Mirrors `_parse_file_path`,
/// plus the range / `L` forms.
fn parse_file_path(raw: &str) -> FileLoc {
    let stripped = raw.trim().trim_matches('`').trim_end();
    let stripped: String = stripped
        .chars()
        .filter(|c| !matches!(c, '\u{0}' | '\n' | '\r' | '\t'))
        .collect();
    let stripped = stripped.trim().to_string();

    let bytes = stripped.as_bytes();
    let (drive_prefix, body) =
        if bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic() {
            (stripped[..2].to_string(), stripped[2..].to_string())
        } else {
            (String::new(), stripped.clone())
        };

    let mut all_parts: Vec<String> = body.split(':').map(|s| s.to_string()).collect();
    // Peel trailing non-numeric column-label segments (bounded by a numeric
    // line still being recoverable).
    while all_parts.len() > 2
        && !is_line_token(&all_parts[all_parts.len() - 1])
        && is_line_token(&all_parts[all_parts.len() - 2])
    {
        all_parts.pop();
    }
    let mut trailing_numeric: Vec<i64> = Vec::new();
    let mut end_line = None;
    let range = if all_parts.len() > 1 {
        all_parts
            .last()
            .and_then(|p| p.split_once('-'))
            .and_then(|(a, b)| Some((line_num(a)?, line_num(b)?)))
    } else {
        None
    };
    if let Some((first, last)) = range {
        all_parts.pop();
        trailing_numeric.push(first);
        end_line = Some(last.max(first));
    } else {
        while all_parts.len() > 1 && is_line_token(&all_parts[all_parts.len() - 1]) {
            if let Some(n) = parse_line_token(&all_parts.pop().unwrap()) {
                trailing_numeric.push(n);
            }
        }
    }
    if trailing_numeric.is_empty() {
        return (stripped, None, None, None, None);
    }
    trailing_numeric.reverse();
    let line = Some(trailing_numeric[0]);
    let start_col = trailing_numeric.get(1).copied();
    let end_col = trailing_numeric.get(2).copied();
    let path = if all_parts.iter().any(|p| !p.is_empty()) {
        all_parts.join(":")
    } else {
        String::new()
    };
    (
        format!("{drive_prefix}{path}"),
        line,
        start_col,
        end_col,
        end_line,
    )
}

/// Percent-encode a path for a SARIF `artifactLocation.uri`, preserving `/`.
/// Mirrors `urllib.parse.quote(rel, safe="/")`.
fn url_quote(s: &str) -> String {
    const SAFE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.-~/";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if SAFE.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// POSIX-style absolute path (`/repo`) is not [`Path::is_absolute`] on Windows
/// but must stay lexical for SARIF parity goldens and Python `Path.as_uri()`.
#[cfg(windows)]
fn is_posix_absolute(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with('/') && !s.starts_with("//")
}

#[cfg(not(windows))]
fn is_posix_absolute(_path: &Path) -> bool {
    false
}

/// Resolve `target_dir` for SARIF without anchoring POSIX `/…` paths to cwd on
/// Windows. Mirrors `target_dir.resolve()` for absolute inputs.
fn sarif_abs_path(path: &Path) -> std::path::PathBuf {
    if path.is_absolute() || is_posix_absolute(path) {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|c| c.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// `file://` URI for an absolute POSIX-style path. A Windows drive path
/// (`C:/repo`) gets the extra `/` (`file:///C:/repo`) and keeps its drive colon.
fn file_uri(posix: &str) -> String {
    match posix.as_bytes() {
        [d, b':', ..] if d.is_ascii_alphabetic() => {
            let (drive, rest) = posix.split_at(2);
            format!("file:///{drive}{}", url_quote(rest))
        }
        _ => format!("file://{}", url_quote(posix)),
    }
}

/// Build the `%SRCROOT%` `file://` URI with a trailing slash. Mirrors
/// `_srcroot_uri` over `target_dir.resolve()` for an already-absolute path.
fn srcroot_uri(target_dir: &Path) -> String {
    let abs = sarif_abs_path(target_dir);
    let uri = file_uri(&abs.to_string_lossy().replace('\\', "/"));
    if uri.ends_with('/') {
        uri
    } else {
        format!("{uri}/")
    }
}

/// `path.canonicalize()` minus the Windows verbatim `\\?\C:\…` prefix (which
/// would yield a bogus `file://` URI); `None` when the path does not exist.
fn sarif_canonical(path: &Path) -> Option<std::path::PathBuf> {
    let c = path.canonicalize().ok()?;
    let plain = c
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .filter(|r| r.as_bytes().get(1) == Some(&b':'))
        .map(std::path::PathBuf::from);
    Some(plain.unwrap_or(c))
}

/// `path` with `.`/`..` collapsed lexically; `None` when that leaves it
/// non-absolute (Windows `C:/..` collapses to `.`), so it is never resolved
/// against the current directory.
fn normalized_absolute(path: &str) -> Option<std::path::PathBuf> {
    let lexical = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    let norm = std::path::PathBuf::from(crate::fs::posix_normpath(&lexical));
    norm.is_absolute().then_some(norm)
}

/// Resolve a finding path to POSIX-relative under the target root. `roots` are
/// the spellings of the root to try (lexical absolute, then symlink-resolved).
/// `Ok(None)` means an absolute path that is not under any of them. Mirrors
/// `_resolve_relative` for the common relative-path case.
fn resolve_relative(path: &str, roots: &[std::path::PathBuf]) -> Result<Option<String>, String> {
    let p = Path::new(path);
    let escapes = || {
        format!(
            "file_path {path:?} escapes target_dir {} via '..'; SARIF requires paths to resolve under %SRCROOT%",
            roots[0].display()
        )
    };
    if p.is_absolute() {
        // Collapse `.`/`..` first: `/repo/src/../lib.rs` stays inside the root,
        // `/repo/../etc/x` lands outside it (Ok(None)).
        let Some(norm) = normalized_absolute(path) else {
            return Ok(None);
        };
        // The finding may spell the root through a symlink (or the root may be
        // given as one), so also try the path's real location.
        let real = sarif_canonical(&norm);
        for cand in std::iter::once(norm.as_path()).chain(real.as_deref()) {
            for root in roots {
                if let Ok(rel) = cand.strip_prefix(root) {
                    return Ok(Some(rel.to_string_lossy().replace('\\', "/")));
                }
            }
        }
        return Ok(None);
    }
    // Windows-style relative path with backslashes.
    if path.contains('\\') {
        if path.split(['/', '\\']).any(|seg| seg == "..") {
            return Err(escapes());
        }
        let parts: Vec<&str> = path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        return Ok(Some(parts.join("/")));
    }
    if p.components().any(|c| c.as_os_str() == "..") {
        return Err(escapes());
    }
    Ok(Some(p.to_string_lossy().replace('\\', "/")))
}

fn rule_id_for(f: &Finding, prefix: &str) -> String {
    match &f.rule_id {
        Some(r) if !r.is_empty() => r.clone(),
        _ => synthesize_rule_id(&f.severity, &f.description, prefix),
    }
}

/// Convert verified findings into a SARIF 2.1.0 run object. Mirrors
/// `findings_to_sarif`. Returns `Err` when a path escapes `target_dir`.
pub fn findings_to_sarif(
    findings: &[Finding],
    tool_version: &str,
    target_dir: &Path,
    rule_id_fallback_prefix: &str,
) -> Result<Value, String> {
    let mut rules: Vec<Value> = Vec::new();
    let mut rule_index_by_id: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut results: Vec<Value> = Vec::new();
    // Resolve the root once (Python `target_dir.resolve()`); keep the lexical
    // spelling too so findings written through either form still match.
    let target_real = sarif_canonical(target_dir).unwrap_or_else(|| sarif_abs_path(target_dir));
    let roots = [sarif_abs_path(target_dir), target_real.clone()];

    for f in findings {
        if f.file_path.trim().is_empty() {
            continue;
        }
        let (file_path, line, start_col, end_col, end_line) = parse_file_path(&f.file_path);
        if file_path.is_empty() || file_path == "." {
            continue;
        }
        let rule_id = rule_id_for(f, rule_id_fallback_prefix);
        if !rule_index_by_id.contains_key(&rule_id) {
            rule_index_by_id.insert(rule_id.clone(), rules.len());
            rules.push(json!({
                "id": rule_id,
                "name": rule_id.replace('/', "_"),
                "shortDescription": {"text": strip_controls(&short_text(&f.description, 120), false)},
                "fullDescription": {"text": strip_controls(if f.description.is_empty() { "advisor finding" } else { &f.description }, true)},
                "defaultConfiguration": {"level": level_for(&f.severity)},
                "help": {"text": strip_controls(if f.fix.is_empty() { "See advisor output for remediation guidance." } else { &f.fix }, true)},
                "properties": {"tags": [format!("severity:{}", f.severity.to_lowercase())]},
            }));
        }
        // An absolute path outside the root must not abort the whole document, nor
        // leak into an uploaded SARIF: the result is kept (so the gate still sees
        // its severity) with only the basename as its location, because Code
        // Scanning rejects an upload that has a result without one.
        let (quoted, in_root) = match resolve_relative(&file_path, &roots)? {
            Some(rel) => (url_quote(&rel), true),
            None => {
                eprintln!(
                    "warning: sarif: file_path {file_path:?} is outside target_dir {}; emitting only its basename as the location",
                    roots[0].display()
                );
                let base = file_path
                    .rsplit(['/', '\\'])
                    .find(|s| !s.is_empty() && *s != "." && *s != "..")
                    .unwrap_or("unknown");
                (url_quote(base), false)
            }
        };

        let mut region = Map::new();
        // No region for an out-of-root result: its line belongs to a file we do not describe.
        if let Some(l) = line.filter(|_| in_root) {
            let start_line = l.clamp(1, SARIF_INT_MAX);
            region.insert("startLine".into(), json!(start_line));
            if let Some(e) = end_line {
                region.insert("endLine".into(), json!(e.clamp(start_line, SARIF_INT_MAX)));
            }
            let start_column = start_col.map(|c| c.clamp(1, SARIF_INT_MAX));
            if let Some(c) = start_column {
                region.insert("startColumn".into(), json!(c));
            }
            if let Some(c) = end_col {
                // endColumn must not precede startColumn (`a.rs:5:9:3`).
                let c = c.clamp(1, SARIF_INT_MAX).max(start_column.unwrap_or(1));
                region.insert("endColumn".into(), json!(c));
            }
        }

        let mut physical = Map::new();
        physical.insert(
            "artifactLocation".into(),
            json!({"uri": quoted, "uriBaseId": "%SRCROOT%"}),
        );
        if !region.is_empty() {
            physical.insert("region".into(), Value::Object(region));
        }

        let line_tok = match line {
            None => "?".to_string(),
            Some(l) => l.to_string(),
        };
        // Out-of-root: hash the full path so distinct files with one basename stay distinct.
        let fingerprint_path = if in_root {
            quoted.clone()
        } else {
            file_path.replace('\\', "/")
        };
        let mut hasher = Sha1::new();
        hasher.update(format!("{rule_id}|{fingerprint_path}|{line_tok}").as_bytes());
        let digest = hasher.finalize();
        let mut head = [0u8; 8];
        head.copy_from_slice(&digest[..8]);
        let fingerprint = format!("{:016x}", u64::from_be_bytes(head));

        let mut props = Map::new();
        props.insert("severity".into(), json!(strip_controls(&f.severity, false)));
        props.insert("evidence".into(), json!(strip_controls(&f.evidence, true)));
        props.insert("fix".into(), json!(strip_controls(&f.fix, true)));
        if !f.expected_vs_actual.is_empty() {
            props.insert(
                "expected_vs_actual".into(),
                json!(strip_controls(&f.expected_vs_actual, true)),
            );
        }

        let mut result = Map::new();
        result.insert("ruleId".into(), json!(rule_id));
        result.insert("ruleIndex".into(), json!(rule_index_by_id[&rule_id]));
        result.insert("level".into(), json!(level_for(&f.severity)));
        result.insert(
            "message".into(),
            json!({"text": strip_controls(if f.description.is_empty() { "advisor finding" } else { &f.description }, true)}),
        );
        result.insert(
            "locations".into(),
            json!([{"physicalLocation": Value::Object(physical)}]),
        );
        result.insert(
            "partialFingerprints".into(),
            json!({"primaryLocationLineHash": fingerprint}),
        );
        result.insert("properties".into(), Value::Object(props));
        results.push(Value::Object(result));
    }

    Ok(json!({
        "$schema": SARIF_SCHEMA_URI,
        "version": SARIF_VERSION,
        "runs": [{
            "tool": {"driver": {
                "name": "advisor",
                "version": tool_version,
                "informationUri": "https://github.com/vzwjustin/advisor",
                "rules": rules,
                "properties": {"advisor_schema_version": SCHEMA_VERSION},
            }},
            "originalUriBaseIds": {"%SRCROOT%": {"uri": srcroot_uri(&target_real)}},
            "results": results,
        }],
    }))
}

/// Serialize a JSON value the way the Python CLI does: `json.dumps(indent=2)`
/// (2-space indent, `ensure_ascii=True`).
pub fn to_pretty_json(value: &Value) -> String {
    crate::jsonutil::ensure_ascii(&serde_json::to_string_pretty(value).unwrap_or_default())
}

/// Rank of a `--fail-on` / `ADVISOR_FAIL_ON` threshold; `None` for `never`
/// (or anything unrecognized), which disables the gate.
pub fn fail_on_rank(threshold: &str) -> Option<u8> {
    match threshold.trim().to_ascii_lowercase().as_str() {
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "critical" => Some(4),
        _ => None,
    }
}

/// Severity rank of one SARIF result. Prefers advisor's own
/// `properties.severity` (advisor's literal `UNKNOWN` ranks highest, like
/// `audit --fail-on`); falls back to the SARIF `level`, which is lossy
/// (CRITICAL and HIGH both emit `error`). Any other unrecognised string comes
/// from a third-party tool and also falls back to `level`.
fn gate_rank(result: &Map<String, Value>) -> u8 {
    let advisor_severity = result
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|p| p.get("severity"))
        .and_then(Value::as_str);
    if let Some(sev) = advisor_severity {
        if sev.trim().eq_ignore_ascii_case("unknown") {
            return u8::MAX;
        }
        if let Some(rank) = fail_on_rank(sev) {
            return rank;
        }
    }
    match result.get("level") {
        Some(Value::String(level)) => match level.as_str() {
            "error" => 3,
            "warning" => 2,
            "note" => 1,
            _ => 0,
        },
        // A missing level means the SARIF default, `warning`.
        _ => 2,
    }
}

/// True when any result in a SARIF document meets or exceeds `gate`. `Err`
/// when the document has no `runs` array, i.e. is not SARIF at all (`{}`, `[]`).
/// Malformed individual runs/results (non-array `results`, non-object results)
/// are skipped rather than treated as errors.
pub fn sarif_gate_tripped(doc: &Value, gate: u8) -> Result<bool, &'static str> {
    let runs = doc
        .get("runs")
        .and_then(Value::as_array)
        .ok_or("not a SARIF document (no \"runs\" array)")?;
    Ok(runs
        .iter()
        .filter_map(|run| run.get("results").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .any(|result| gate_rank(result) >= gate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sarif_gate_thresholds_and_fallbacks() {
        let doc = json!({"runs": [{"results": [
            {"level": "error", "properties": {"severity": "MEDIUM"}},
            {"level": "note"}
        ]}]});
        // Advisor severity (MEDIUM) wins over the SARIF level (error).
        assert_eq!(
            sarif_gate_tripped(&doc, fail_on_rank("medium").unwrap()),
            Ok(true)
        );
        assert_eq!(
            sarif_gate_tripped(&doc, fail_on_rank("high").unwrap()),
            Ok(false)
        );
        // Third-party SARIF: `error` maps to high, never critical.
        let third_party = json!({"runs": [{"results": [{"level": "error"}]}]});
        assert_eq!(
            sarif_gate_tripped(&third_party, fail_on_rank("high").unwrap()),
            Ok(true)
        );
        assert_eq!(
            sarif_gate_tripped(&third_party, fail_on_rank("critical").unwrap()),
            Ok(false)
        );
        // Missing level defaults to warning (medium).
        let no_level = json!({"runs": [{"results": [{}]}]});
        assert_eq!(
            sarif_gate_tripped(&no_level, fail_on_rank("medium").unwrap()),
            Ok(true)
        );
        // Hostile run/result shapes inside a SARIF doc are skipped, not fatal.
        for bad in [
            json!({"runs": [{"results": 5}]}),
            json!({"runs": [{"results": ["x", {"properties": 1, "level": 7}]}]}),
            json!({"runs": [1, "x"]}),
        ] {
            assert_eq!(
                sarif_gate_tripped(&bad, fail_on_rank("critical").unwrap()),
                Ok(false)
            );
        }
        assert_eq!(fail_on_rank("never"), None);
        assert_eq!(fail_on_rank(" HIGH "), Some(3));
    }

    #[test]
    fn sarif_gate_rejects_json_that_is_not_sarif() {
        let gate = fail_on_rank("critical").unwrap();
        for not_sarif in [
            json!({}),
            json!([]),
            json!([1, 2]),
            json!({"runs": {"results": []}}),
            json!({"runs": null}),
            json!("sarif"),
        ] {
            assert!(sarif_gate_tripped(&not_sarif, gate).is_err(), "{not_sarif}");
        }
        // A real document with zero runs is valid SARIF and simply does not trip.
        assert_eq!(sarif_gate_tripped(&json!({"runs": []}), gate), Ok(false));
    }

    #[test]
    fn sarif_gate_ranks_unrecognised_advisor_severity_as_highest() {
        // `audit --fail-on` ranks UNKNOWN 99; the gate must agree even though SARIF
        // emits level `warning` for it.
        let doc = json!({"runs": [{"results": [
            {"properties": {"severity": "UNKNOWN"}, "level": "warning"}
        ]}]});
        let high = fail_on_rank("high").unwrap();
        assert_eq!(sarif_gate_tripped(&doc, high), Ok(true));
        assert_eq!(
            sarif_gate_tripped(&doc, fail_on_rank("critical").unwrap()),
            Ok(true)
        );
        // Third-party tools may put anything in properties.severity: only the literal
        // UNKNOWN is special, anything else unrecognised falls back to `level`.
        let third_party = json!({"runs": [{"results": [
            {"properties": {"severity": "moderate"}, "level": "warning"},
            {"properties": {"severity": "info"}, "level": "note"}
        ]}]});
        assert_eq!(
            sarif_gate_tripped(&third_party, fail_on_rank("critical").unwrap()),
            Ok(false)
        );
        assert_eq!(sarif_gate_tripped(&third_party, high), Ok(false));
        assert_eq!(
            sarif_gate_tripped(&third_party, fail_on_rank("medium").unwrap()),
            Ok(true)
        );
    }

    // Reference values captured from the Python implementation.
    #[test]
    fn rule_id_matches_python() {
        assert_eq!(
            synthesize_rule_id("HIGH", "SQL injection in query builder", "advisor"),
            "advisor/high/d20d606a67707625"
        );
        // Slug is severity-independent; only the severity segment changes.
        assert_eq!(
            synthesize_rule_id("low", "SQL injection in query builder", "advisor"),
            "advisor/low/d20d606a67707625"
        );
    }

    #[test]
    fn level_mapping() {
        assert_eq!(level_for("CRITICAL"), "error");
        assert_eq!(level_for("high"), "error");
        assert_eq!(level_for("MEDIUM"), "warning");
        assert_eq!(level_for("LOW"), "note");
        assert_eq!(level_for("bogus"), "warning");
    }

    fn golden() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/parity/sarif.json")).unwrap()
    }

    #[test]
    fn parse_file_path_matches_python() {
        let g = golden();
        for (raw, expected) in g["parse_file_path"].as_object().unwrap() {
            let (path, line, sc, ec, end_line) = parse_file_path(raw);
            let exp = expected.as_array().unwrap();
            assert_eq!(Value::from(path), exp[0], "raw={raw:?}");
            let to_opt = |v: Option<i64>| v.map(Value::from).unwrap_or(Value::Null);
            assert_eq!(to_opt(line), exp[1], "raw={raw:?} line");
            assert_eq!(to_opt(sc), exp[2], "raw={raw:?} start_col");
            assert_eq!(to_opt(ec), exp[3], "raw={raw:?} end_col");
            assert_eq!(end_line, None, "raw={raw:?} end_line");
        }
    }

    #[test]
    fn parse_file_path_accepts_line_ranges_and_l_prefix() {
        let p = |raw: &str| parse_file_path(raw);
        let loc = |path: &str, l, sc, ec, el| (path.to_string(), l, sc, ec, el);
        assert_eq!(
            p("src/a.rs:10-20"),
            loc("src/a.rs", Some(10), None, None, Some(20))
        );
        assert_eq!(
            p("src/a.rs:L10-L20"),
            loc("src/a.rs", Some(10), None, None, Some(20))
        );
        // A reversed range never yields endLine < startLine.
        assert_eq!(
            p("src/a.rs:20-10"),
            loc("src/a.rs", Some(20), None, None, Some(20))
        );
        assert_eq!(
            p("src/a.rs:L42"),
            loc("src/a.rs", Some(42), None, None, None)
        );
        assert_eq!(
            p("src/a.rs:L42:5"),
            loc("src/a.rs", Some(42), Some(5), None, None)
        );
        assert_eq!(
            p("C:\\src\\a.py:L7"),
            loc("C:\\src\\a.py", Some(7), None, None, None)
        );
        // Not a line spec: path stays whole.
        assert_eq!(p("src/a-b.rs"), loc("src/a-b.rs", None, None, None, None));
        assert_eq!(p("src/a.rs:Lx"), loc("src/a.rs:Lx", None, None, None, None));
        assert_eq!(p("src/a.rs:L"), loc("src/a.rs:L", None, None, None, None));
    }

    #[test]
    fn range_and_l_prefix_reach_the_sarif_region() {
        let f = |fp: &str| Finding {
            file_path: fp.into(),
            severity: "LOW".into(),
            description: "d".into(),
            evidence: String::new(),
            fix: String::new(),
            rule_id: None,
            expected_vs_actual: String::new(),
        };
        let doc = findings_to_sarif(
            &[f("src/a.rs:10-20"), f("src/b.rs:L42"), f("src/c.rs:5:9:3")],
            "t",
            Path::new("/repo"),
            "advisor",
        )
        .unwrap();
        let res = &doc["runs"][0]["results"];
        let loc = |i: usize| &res[i]["locations"][0]["physicalLocation"];
        assert_eq!(loc(0)["artifactLocation"]["uri"], "src/a.rs");
        assert_eq!(loc(0)["region"]["startLine"], 10);
        assert_eq!(loc(0)["region"]["endLine"], 20);
        assert_eq!(loc(1)["artifactLocation"]["uri"], "src/b.rs");
        assert_eq!(loc(1)["region"]["startLine"], 42);
        // endColumn is never left before startColumn.
        assert_eq!(loc(2)["region"]["startColumn"], 9);
        assert_eq!(loc(2)["region"]["endColumn"], 9);
    }

    #[test]
    fn windows_drive_srcroot_uri_keeps_drive_colon() {
        assert_eq!(file_uri("C:/repo"), "file:///C:/repo");
        assert_eq!(file_uri("/repo"), "file:///repo");
        assert_eq!(file_uri("/a b/c"), "file:///a%20b/c");
    }

    #[cfg(unix)]
    #[test]
    fn non_canonical_target_and_outside_path_do_not_abort_the_document() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(real.join("src/a.rs"), "").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let f = |fp: &str| Finding {
            file_path: fp.into(),
            severity: "LOW".into(),
            description: "d".into(),
            evidence: String::new(),
            fix: String::new(),
            rule_id: None,
            expected_vs_actual: String::new(),
        };
        let real_abs = real.canonicalize().unwrap().join("src/a.rs");
        let outside = "/definitely/not/under/the/root.rs:3";
        let doc = findings_to_sarif(
            &[
                f(real_abs.to_str().unwrap()),
                f(link.join("src/a.rs").to_str().unwrap()),
                f(outside),
            ],
            "t",
            &link,
            "advisor",
        )
        .expect("one outside path must not abort the whole write");
        let res = &doc["runs"][0]["results"];
        let uri = |i: usize| &res[i]["locations"][0]["physicalLocation"]["artifactLocation"];
        assert_eq!(uri(0)["uri"], "src/a.rs");
        assert_eq!(uri(0)["uriBaseId"], "%SRCROOT%");
        assert_eq!(uri(1)["uri"], "src/a.rs");
        // Outside path: the result is kept (the gate still sees it) with a minimal
        // location (Code Scanning needs one): the basename only, no region, and
        // none of the absolute path's parent directories.
        assert_eq!(res[2]["properties"]["severity"], "LOW");
        assert_eq!(uri(2)["uri"], "root.rs");
        assert_eq!(uri(2)["uriBaseId"], "%SRCROOT%");
        assert!(
            res[2]["locations"][0]["physicalLocation"]
                .get("region")
                .is_none()
        );
        let text = doc.to_string();
        assert!(
            !text.contains("definitely") && !text.contains("under"),
            "{text}"
        );
        // `..` that stays inside the root is normalised, not rejected.
        let real_root = real.canonicalize().unwrap();
        let inside = format!("{}/src/../src/a.rs:7", real_root.display());
        let doc = findings_to_sarif(&[f(&inside)], "t", &link, "advisor").unwrap();
        let loc = &doc["runs"][0]["results"][0]["locations"][0]["physicalLocation"];
        assert_eq!(loc["artifactLocation"]["uri"], "src/a.rs");
        assert_eq!(loc["region"]["startLine"], 7);
        // `..` that climbs out of the root takes the outside-path route (no abort, basename only).
        let escape = format!("{}/../../etc/passwd", real_root.display());
        let doc = findings_to_sarif(&[f(&escape)], "t", &link, "advisor").unwrap();
        let loc = &doc["runs"][0]["results"][0]["locations"][0]["physicalLocation"];
        assert_eq!(loc["artifactLocation"]["uri"], "passwd");
        assert!(!doc.to_string().contains("etc/passwd"));
    }

    #[test]
    fn normalized_absolute_collapses_dots_and_never_returns_a_relative_path() {
        use std::path::PathBuf;
        #[cfg(unix)]
        {
            assert_eq!(
                normalized_absolute("/repo/src/../lib.rs"),
                Some(PathBuf::from("/repo/lib.rs"))
            );
            assert_eq!(normalized_absolute("/repo/../.."), Some(PathBuf::from("/")));
        }
        // Windows: collapsing past the drive leaves a relative path, which must
        // not be resolved against the current directory.
        #[cfg(windows)]
        {
            assert_eq!(normalized_absolute("C:/repo/../../x"), None);
            assert_eq!(normalized_absolute("C:\\.."), None);
            assert_eq!(
                normalized_absolute("C:\\repo\\src\\..\\a.rs"),
                Some(PathBuf::from("C:/repo/a.rs"))
            );
        }
    }

    #[test]
    fn short_text_matches_python() {
        let g = golden();
        let st = &g["short_text"];
        assert_eq!(
            short_text("a short one", 120),
            st["short"].as_str().unwrap()
        );
        assert_eq!(
            short_text(&"x".repeat(200), 120),
            st["long"].as_str().unwrap()
        );
        assert_eq!(
            short_text("line1\nline2\tcol", 120),
            st["newlines"].as_str().unwrap()
        );
        assert_eq!(short_text("", 120), st["empty"].as_str().unwrap());
    }

    #[test]
    fn strip_controls_matches_python() {
        let g = golden();
        let sc = &g["strip_controls"];
        assert_eq!(
            strip_controls("a\x00b\x07c d", false),
            sc["inline"].as_str().unwrap()
        );
        assert_eq!(
            strip_controls("a\nb\tc\x00d", true),
            sc["block"].as_str().unwrap()
        );
    }

    #[test]
    fn findings_to_sarif_matches_python() {
        let g = golden();
        let f = |fp: &str,
                 sev: &str,
                 desc: &str,
                 ev: &str,
                 fix: &str,
                 rule: Option<&str>,
                 eva: &str| Finding {
            file_path: fp.into(),
            severity: sev.into(),
            description: desc.into(),
            evidence: ev.into(),
            fix: fix.into(),
            rule_id: rule.map(|s| s.into()),
            expected_vs_actual: eva.into(),
        };
        let findings = vec![
            f(
                "src/auth.py:42:5:15",
                "HIGH",
                "SQL injection in query",
                "user input concatenated",
                "use params",
                None,
                "",
            ),
            f(
                "src/auth.py:99",
                "high",
                "SQL injection in query",
                "another spot",
                "use params",
                None,
                "",
            ),
            f(
                "lib/x.py",
                "LOW",
                "weak hash",
                "md5",
                "sha256",
                Some("advisor/custom/1"),
                "expected sha -> got md5",
            ),
            f(
                "a.py:0",
                "medium",
                "file-level note",
                "n/a",
                "n/a",
                None,
                "",
            ),
        ];
        let doc = findings_to_sarif(
            &findings,
            env!("CARGO_PKG_VERSION"),
            Path::new("/repo"),
            "advisor",
        )
        .unwrap();
        assert_eq!(to_pretty_json(&doc), g["doc"].as_str().unwrap());
    }
}
