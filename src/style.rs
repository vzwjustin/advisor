//! Port of the terminal-styling helpers in `advisor/_style.py`.
//!
//! [`strip_ansi`] sanitizes untrusted text (e.g. paths echoed from a target
//! repo) before it is printed; [`writeln_stdout`] and [`ignore_sigpipe`] keep a
//! closed pipe from panicking the CLI. The color/glyph/box helpers live in
//! `main.rs`.

use std::io::{self, Write};

use regex::Regex;
use std::sync::LazyLock;

/// Ignore `SIGPIPE` on Unix so writes to a closed downstream pipe return
/// [`io::ErrorKind::BrokenPipe`] instead of terminating the process.
#[cfg(unix)]
pub fn ignore_sigpipe() {
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGPIPE: i32 = 13;
    const SIG_IGN: usize = 1;
    unsafe {
        signal(SIGPIPE, SIG_IGN);
    }
}

#[cfg(not(unix))]
pub fn ignore_sigpipe() {}

/// Result of a stdout write when the downstream reader may have closed early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdoutWrite {
    Ok,
    BrokenPipe,
}

/// Write `text` plus a newline to stdout. A broken pipe is not an error for the
/// CLI — mirrors Python `_print` / `BrokenPipeError` → exit 0.
pub fn writeln_stdout(text: &str) -> StdoutWrite {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return StdoutWrite::BrokenPipe,
        Err(e) => {
            eprintln!("write error: {e}");
            return StdoutWrite::Ok;
        }
    }
    match out.write_all(b"\n") {
        Ok(()) => StdoutWrite::Ok,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => StdoutWrite::BrokenPipe,
        Err(e) => {
            eprintln!("write error: {e}");
            StdoutWrite::Ok
        }
    }
}

// Matches, in order: a full CSI sequence (7-bit `ESC [` or 8-bit U+009B, then
// parameter, intermediate and final bytes per ECMA-48); a terminated string
// sequence (OSC `]`, DCS `P`, SOS `X`, PM `^`, APC `_`, or their 8-bit
// introducers) ending in BEL, ST (`ESC \`) or U+009C; any other ESC sequence
// (`ESC c`, `ESC ( 0`, ...).
static ANSI_STRIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\x1b\[|\x{9b})[0-?]*[ -/]*[@-~]|(?:\x1b[\]PX^_]|[\x{90}\x{98}\x{9d}\x{9e}\x{9f}])[^\x07\x1b\x{80}-\x{9f}]*(?:\x07|\x{9c}|\x1b\\)|\x1b[ -/]*[0-~]",
    )
    .expect("ANSI strip regex is a valid compile-time constant")
});

/// Remove terminal escape sequences and control characters from `text`.
///
/// Safe for untrusted input copied from a target repository: after the escape
/// sequences are removed, every remaining control character (a stray ESC from
/// an unterminated sequence, `\r`, backspace, DEL, C1) is dropped too, except
/// `\t` and `\n`.
pub fn strip_ansi(text: &str) -> String {
    ANSI_STRIP_RE
        .replace_all(text, "")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_sgr_color() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
    }

    #[test]
    fn strips_osc_hyperlink() {
        // OSC 8 hyperlink wrapper, terminated by BEL.
        let s = "\x1b]8;;https://example.com\x07link\x1b]8;;\x07";
        assert_eq!(strip_ansi(s), "link");
    }

    #[test]
    fn leaves_plain_text() {
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(
            strip_ansi("tab\there\nnew line — ✓"),
            "tab\there\nnew line — ✓"
        );
    }

    #[test]
    fn strips_every_escape_family() {
        for (input, want) in [
            ("a\x1bP1$r0m\x1b\\b", "ab"),                // DCS
            ("a\x1b_Gi=1;payload\x1b\\b", "ab"),         // APC
            ("a\x1b^private\x1b\\b", "ab"),              // PM
            ("a\x1bXsos\x07b", "ab"),                    // SOS
            ("a\x1bcb", "ab"),                           // RIS
            ("a\x1b(0b", "ab"),                          // charset switch
            ("a\x1b[1 qb", "ab"),                        // CSI with intermediate
            ("a\x1b[>cb", "ab"),                         // CSI with `>` param
            ("a\x1b[38:2:1:2:3mb", "ab"),                // CSI with `:` params
            ("a\u{9b}31mb\u{9b}2Jc", "abc"),             // 8-bit CSI
            ("a\u{9d}0;title\u{9c}b", "ab"),             // 8-bit OSC
            ("a\u{90}data\u{9c}b", "ab"),                // 8-bit DCS
            ("a\x1b]0;unterminated", "a0;unterminated"), // no ESC survives
        ] {
            let got = strip_ansi(input);
            assert_eq!(got, want, "input {input:?}");
            assert!(!got.contains('\x1b'), "ESC left in {input:?}");
        }
    }

    #[test]
    fn repeated_8bit_introducers_are_linear() {
        // An 8-bit OSC body used to run on past later C1 introducers, so each
        // match attempt scanned to the end of the input: quadratic.
        let input = "\u{9d}\u{9b}m".repeat(100_000); // 500 KB
        let start = std::time::Instant::now();
        let out = strip_ansi(&input);
        let took = start.elapsed();
        assert_eq!(out, "");
        assert!(took < std::time::Duration::from_secs(1), "took {took:?}");
    }

    #[test]
    fn mojibake_curly_quotes_do_not_eat_text() {
        // “a” middle “b” decoded as Latin-1: each quote leaves `â` U+0080 U+009C/D.
        // The U+009D of a closing quote must not start an OSC that runs to the
        // next opening quote's U+009C and swallows the text between them.
        let q = |c: char| format!("\u{e2}\u{80}{c}");
        let (open, close) = (q('\u{9c}'), q('\u{9d}'));
        let input = format!("{open}a{close} middle text {open}b{close}");
        assert_eq!(
            strip_ansi(&input),
            "\u{e2}a\u{e2} middle text \u{e2}b\u{e2}"
        );
    }

    #[test]
    fn drops_bare_control_characters_but_keeps_tab_and_newline() {
        assert_eq!(strip_ansi("a\rb\x08c\x7fd\u{85}e\x00f"), "abcdef");
        assert_eq!(
            strip_ansi("line one\r\nline two\tx"),
            "line one\nline two\tx"
        );
    }

    #[test]
    #[cfg(unix)]
    fn ignore_sigpipe_maps_closed_pipe_to_broken_pipe_error() {
        use std::os::unix::net::UnixStream;

        ignore_sigpipe();
        let (reader, mut writer) = UnixStream::pair().expect("pipe");
        drop(reader);
        let err = writer.write_all(b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
