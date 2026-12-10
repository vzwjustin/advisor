//! Version resolution.
//!
//! The binary's version is its compile-time crate version
//! (`CARGO_PKG_VERSION`), set in `Cargo.toml` and tagged as `vX.Y.Z` at release.

/// Return the advisor version string.
pub fn resolve_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_nonempty_and_dotted() {
        let v = resolve_version();
        assert!(!v.is_empty());
        assert!(
            v.split('.').count() >= 2,
            "expected dotted version, got {v}"
        );
    }
}
