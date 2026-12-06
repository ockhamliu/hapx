// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! URI/path conversion and project ownership.
//!
//! The `url` crate handles parsing and native `file:` conversions; a pure
//! percent-decoder covers cross-platform fixture URIs. Ownership is the
//! longest canonical path prefix; a URI outside every known project is never
//! routed to an arbitrary first project.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use url::Url;

/// Convert a `file:` URI to a filesystem path. Non-file URIs are rejected.
pub(crate) fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let url = Url::parse(uri).with_context(|| format!("invalid URI `{uri}`"))?;
    if url.scheme() != "file" {
        bail!(
            "only file: URIs are routable, got scheme `{}`",
            url.scheme()
        );
    }
    // Windows drive letters like `/C:%5C...` must not be treated as POSIX
    // paths by `to_file_path` on Unix hosts.
    if !drive_letter_path(url.path())
        && let Ok(path) = url.to_file_path()
    {
        return Ok(path);
    }
    // Fallback for cross-platform fixtures: percent-decode the URL path and
    // strip the leading slash Windows drive letters arrive with.
    uri_fallback_path(&url)
}

/// Convert a filesystem path to a `file:` URI.
pub(crate) fn path_to_uri(path: &Path) -> Result<String> {
    let path = &arkts_lsp::text::normalize_path_spelling(path);
    if let Ok(url) = Url::from_file_path(path) {
        return Ok(url.to_string());
    }
    // Cross-platform fallback: literal percent encoding of the absolute path.
    let absolute = if path.is_absolute() || has_drive_letter(path) {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(format!(
        "file:///{}",
        percent_encode(&absolute.to_string_lossy())
    ))
}

/// Is `path` a Windows-style drive-letter path like `C:\\foo`?
fn has_drive_letter(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let mut chars = text.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some(_)) if drive.is_ascii_alphabetic()
    )
}

/// Index of the root whose canonical path is the longest prefix of `path`.
///
/// `roots` must be canonical, absolute, and sorted. The comparison uses
/// normalized components so both sides may contain `.`/`..` segments, and the
/// longest matching prefix wins.
pub(crate) fn owner_index(roots: &[PathBuf], path: &Path) -> Option<usize> {
    owner_index_normalized(roots, path).or_else(|| {
        let canonical = canonicalize_with_missing_tail(path)?;
        owner_index_normalized(roots, &canonical)
    })
}

fn owner_index_normalized(roots: &[PathBuf], path: &Path) -> Option<usize> {
    let normalized = normalize(path);
    let mut best: Option<(usize, usize)> = None;
    for (index, root) in roots.iter().enumerate() {
        let prefix = normalize(root);
        if normalized.starts_with(&prefix)
            && best.is_none_or(|(_, best_len)| prefix.len() > best_len)
        {
            best = Some((index, prefix.len()));
        }
    }
    best.map(|(index, _)| index)
}

/// Canonicalize the longest existing prefix and append any missing tail.
///
/// Editors can publish URIs for new files before they exist, while macOS and
/// symlinked workspaces can spell an existing project differently from its
/// canonical discovery root. Resolving the closest existing ancestor covers
/// both without requiring the document itself to be present on disk.
fn canonicalize_with_missing_tail(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(mut canonical) = current.canonicalize() {
            canonical = arkts_lsp::text::normalize_path_spelling(canonical);
            for component in tail.iter().rev() {
                canonical.push(component);
            }
            return Some(canonical);
        }
        tail.push(current.file_name()?.to_os_string());
        current = current.parent()?;
    }
}

/// Does the URL path look like `/C:%5C...` (a Windows drive letter)?
fn drive_letter_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

/// Decode the URL path of a parsed `file:` URI, mapping Windows drive
/// letters (`/C:/...` or `/C:\\...`) back to `C:/...`.
fn uri_fallback_path(url: &Url) -> Result<PathBuf> {
    let mut decoded = percent_decode(url.path())?;
    if let Some(rest) = decoded.strip_prefix('/')
        && let (Some(drive), Some(':')) = (rest.chars().next(), rest.chars().nth(1))
        && drive.is_ascii_alphabetic()
    {
        decoded = rest.to_owned();
    }
    Ok(PathBuf::from(decoded))
}
/// Normalize a path into plain components, resolving `.` and `..`.
fn normalize(path: &Path) -> Vec<String> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => components.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                components.pop();
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    components
}

/// Percent-decode `input` as UTF-8, rejecting malformed escapes and bytes.
fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = bytes
                    .get(index + 1..index + 3)
                    .with_context(|| format!("truncated percent escape in `{input}`"))?;
                let value = std::str::from_utf8(hex)
                    .ok()
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .with_context(|| {
                        format!(
                            "invalid percent escape `%{}` in `{input}`",
                            String::from_utf8_lossy(hex)
                        )
                    })?;
                decoded.push(value);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).with_context(|| format!("URI `{input}` is not valid UTF-8"))
}

/// Percent-encode every byte except unreserved characters, `/`, and `:`
/// (the latter keeps Windows drive letters readable in URIs).
fn percent_encode(input: &str) -> String {
    fn unreserved(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
    }
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        if unreserved(byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_unicode_and_percent_encoding_round_trip() {
        #[cfg(unix)]
        let (text, expected) = (
            "file:///tmp/a%20b/%E4%B8%AD%E6%96%87/main.ets",
            PathBuf::from("/tmp/a b/中文/main.ets"),
        );
        #[cfg(windows)]
        let (text, expected) = (
            "file:///C:/tmp/a%20b/%E4%B8%AD%E6%96%87/main.ets",
            PathBuf::from(r"C:\tmp\a b\中文\main.ets"),
        );
        let uri = uri_to_path(text).unwrap();
        assert_eq!(uri, expected);
        assert_eq!(
            path_to_uri(&uri).unwrap(),
            Url::from_file_path(&uri).unwrap().to_string()
        );
    }

    #[test]
    fn percent_decode_handles_literal_slashes_and_plus() {
        assert_eq!(percent_decode("%2Ftmp%2Fdemo").unwrap(), "/tmp/demo");
        // LSP percent encoding never turns `+` into a space.
        assert_eq!(percent_decode("a+b").unwrap(), "a+b");
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%2").is_err());
    }

    #[test]
    fn fallback_decodes_cross_platform_style_paths() {
        // Windows drive letters survive the percent-encoded fallback.
        let windows = uri_to_path("file:///C:%5CUsers%5Cuser%5Cmain.ets").unwrap();
        assert_eq!(windows, PathBuf::from("C:\\Users\\user\\main.ets"));
        #[cfg(unix)]
        assert_eq!(
            path_to_uri(&windows).unwrap(),
            "file:///C:%5CUsers%5Cuser%5Cmain.ets"
        );
        #[cfg(windows)]
        assert_eq!(
            path_to_uri(&windows).unwrap(),
            "file:///C:/Users/user/main.ets"
        );
    }

    #[test]
    fn owner_index_uses_the_longest_prefix() {
        let roots = vec![
            PathBuf::from("/workspace/apps"),
            PathBuf::from("/workspace/apps/demo"),
            PathBuf::from("/workspace/other"),
        ];
        assert_eq!(
            owner_index(&roots, Path::new("/workspace/apps/demo/entry/main.ets")).unwrap(),
            1
        );
        assert_eq!(
            owner_index(&roots, Path::new("/workspace/apps/other/entry/main.ets")).unwrap(),
            0
        );
        assert_eq!(
            owner_index(&roots, Path::new("/workspace/apps/demo/../other/main.ets")).unwrap(),
            0
        );
        assert_eq!(
            owner_index(&roots, Path::new("/workspace/apps/../apps/demo/main.ets")).unwrap(),
            1
        );
    }

    #[test]
    fn owner_index_returns_none_outside_every_root() {
        let roots = vec![PathBuf::from("/workspace/apps")];
        assert_eq!(
            owner_index(&roots, Path::new("/workspace/apps2/main.ets")),
            None
        );
        assert_eq!(owner_index(&roots, Path::new("/elsewhere/main.ets")), None);
    }

    #[cfg(unix)]
    #[test]
    fn owner_index_resolves_symlinked_roots_and_missing_documents() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("real/project");
        std::fs::create_dir_all(project.join("entry")).unwrap();
        let alias = directory.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        let roots = vec![project.canonicalize().unwrap()];

        assert_eq!(owner_index(&roots, &alias.join("entry/new.ets")), Some(0));
    }

    #[test]
    fn non_file_uris_are_rejected() {
        let error = uri_to_path("untitled:Untitled-1").unwrap_err();
        assert!(error.to_string().contains("only file: URIs"));
    }
}
