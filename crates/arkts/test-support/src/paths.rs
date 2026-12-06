//! Decoding LSP location URIs for fixture comparisons.
//!
//! [`lsp_types::Location::uri`] is a URI, and `Url::path()` is **percent-
//! encoded**: a root that contains a space arrives as `Application%20Support`.
//! A fixture that compares that spelling against a real filesystem root with
//! `starts_with` therefore never matches, which is exactly the defect the
//! opt-in SDK harness used to hit on the managed toolchain root.
//!
//! This module is the one place the fixtures turn a location back into a path.
//! The decoding itself is the production [`arkts_lsp::text::uri_to_path`], whose
//! contract is the exact inverse of `path_to_uri`; nothing here re-implements
//! percent-decoding.

use std::path::PathBuf;

/// The filesystem path a location's URI names, or `None` when the URI is not a
/// local `file:` URI the decoder understands.
pub fn location_path(location: &lsp_types::Location) -> Option<PathBuf> {
    arkts_lsp::text::uri_to_path(location.uri.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_lsp::text::path_to_uri;

    /// The regression for the percent-encoding defect: a root that contains a
    /// space must still be recognised as the location's root. The old
    /// `PathBuf::from(location.uri.path())` compared `Application%20Support`
    /// against `Application Support` and failed.
    #[test]
    fn a_root_with_a_space_compares_through_the_decoded_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("Application Support/DevEco");
        let declaration = root.join("sdk/default/openharmony/ets/component/text.d.ts");
        std::fs::create_dir_all(declaration.parent().expect("parent")).expect("sdk tree");
        std::fs::write(&declaration, "declare const Text: string;").expect("declaration");

        let uri = path_to_uri(&declaration);
        assert!(
            uri.contains("Application%20Support"),
            "the URI is percent-encoded: {uri}"
        );
        let location = lsp_types::Location {
            uri: uri.parse().expect("a valid URI"),
            range: lsp_types::Range::default(),
        };
        let decoded = location_path(&location).expect("the location decodes");
        assert_eq!(decoded, declaration);
        assert!(
            decoded.starts_with(&root),
            "{} must be under {}",
            decoded.display(),
            root.display()
        );
    }
}
