// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Protocol shapes to the stable report shapes shared by both backends.
//!
//! The native backend answers typed `lsp_types` values and the DevEco backend
//! answers `serde_json::Value`; both meet here so a location, a hover or an
//! outline entry has one JSON spelling and one coordinate projection. File text
//! for a location outside the target file is read lazily; an unreadable file
//! leaves `range` absent and records one warning instead of inventing columns.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use arkts_lsp::text::uri_to_path;

use super::{
    coords::{ScalarRange, TextCoordinates as Coordinates, WireEncoding, WirePosition, WireRange},
    result::{HoverContents, LocationReport, SymbolReport, Warning},
};

/// File text needed to project wire columns to scalar columns.
pub(crate) struct TextStore {
    overlay_file: PathBuf,
    overlay: Arc<str>,
    cache: HashMap<PathBuf, Option<Coordinates>>,
}

impl TextStore {
    pub(crate) fn new(overlay_file: PathBuf, overlay: Arc<str>) -> Self {
        Self {
            overlay_file,
            overlay,
            cache: HashMap::new(),
        }
    }

    /// The coordinates for `path`, or `None` when the file cannot be read.
    fn coordinates(&mut self, path: &Path) -> Option<Coordinates> {
        if path == self.overlay_file {
            return Some(Coordinates::new(Arc::clone(&self.overlay)));
        }
        if let Some(cached) = self.cache.get(path) {
            return cached.clone();
        }
        let text = std::fs::read_to_string(path).ok();
        let coordinates = text.map(Coordinates::new);
        self.cache.insert(path.to_path_buf(), coordinates.clone());
        coordinates
    }

    /// Project a wire range in `uri` to the CLI range, recording why it could
    /// not when the file text is unavailable.
    pub(crate) fn range(
        &mut self,
        uri: &str,
        protocol: WireRange,
        encoding: WireEncoding,
        warnings: &mut Vec<Warning>,
    ) -> Option<ScalarRange> {
        let Some(path) = uri_to_path(uri) else {
            push_warning(
                warnings,
                "location-uri",
                format!("cannot map location URI {uri} to a file path"),
            );
            return None;
        };
        match self.coordinates(&path) {
            Some(coordinates) => Some(coordinates.scalar_range(protocol, encoding)),
            None => {
                push_warning(
                    warnings,
                    "location-unreadable",
                    format!(
                        "cannot read {}; its range is reported in {} wire units only",
                        path.display(),
                        encoding.as_str()
                    ),
                );
                None
            }
        }
    }
}

pub(crate) fn wire_position(line: u32, character: u32) -> WirePosition {
    WirePosition { line, character }
}

pub(crate) fn wire_range(
    start_line: u32,
    start_character: u32,
    end_line: u32,
    end_character: u32,
) -> WireRange {
    WireRange {
        start: wire_position(start_line, start_character),
        end: wire_position(end_line, end_character),
    }
}

pub(crate) fn lsp_range(range: lsp_types::Range) -> WireRange {
    wire_range(
        range.start.line,
        range.start.character,
        range.end.line,
        range.end.character,
    )
}

pub(crate) fn location_report(
    uri: &str,
    protocol: WireRange,
    encoding: WireEncoding,
    store: &mut TextStore,
    warnings: &mut Vec<Warning>,
) -> LocationReport {
    let file = uri_to_path(uri).map(|path| {
        arkts_lsp::text::normalize_path_spelling(path)
            .display()
            .to_string()
    });
    let range = store.range(uri, protocol, encoding, warnings);
    LocationReport {
        uri: uri.to_owned(),
        file,
        range,
        protocol_range: protocol,
        column_encoding: encoding.as_str().to_owned(),
    }
}

pub(crate) fn push_warning(
    warnings: &mut Vec<Warning>,
    code: impl Into<String>,
    message: impl Into<String>,
) {
    let warning = Warning::new(code, message);
    if !warnings
        .iter()
        .any(|existing| existing.code == warning.code && existing.message == warning.message)
    {
        warnings.push(warning);
    }
}

/// Normalize the protocol's three hover-content shapes.
pub(crate) fn hover_contents(contents: lsp_types::HoverContents) -> HoverContents {
    match contents {
        lsp_types::HoverContents::Scalar(lsp_types::MarkedString::String(value)) => HoverContents {
            kind: "plaintext".to_owned(),
            value,
        },
        lsp_types::HoverContents::Scalar(lsp_types::MarkedString::LanguageString(string)) => {
            HoverContents {
                kind: "markdown".to_owned(),
                value: format!("```{}\n{}\n```", string.language, string.value),
            }
        }
        lsp_types::HoverContents::Array(items) => {
            let mut kind = "plaintext";
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    lsp_types::MarkedString::String(value) => parts.push(value),
                    lsp_types::MarkedString::LanguageString(string) => {
                        kind = "markdown";
                        parts.push(format!("```{}\n{}\n```", string.language, string.value));
                    }
                }
            }
            HoverContents {
                kind: kind.to_owned(),
                value: parts.join("\n\n"),
            }
        }
        lsp_types::HoverContents::Markup(markup) => HoverContents {
            kind: match markup.kind {
                lsp_types::MarkupKind::PlainText => "plaintext",
                lsp_types::MarkupKind::Markdown => "markdown",
            }
            .to_owned(),
            value: markup.value,
        },
    }
}

pub(crate) fn symbol_report(
    symbol: &lsp_types::DocumentSymbol,
    store: &mut TextStore,
    uri: &str,
    encoding: WireEncoding,
    warnings: &mut Vec<Warning>,
) -> SymbolReport {
    let protocol_range = lsp_range(symbol.range);
    let protocol_selection_range = lsp_range(symbol.selection_range);
    SymbolReport {
        name: symbol.name.clone(),
        detail: symbol.detail.clone(),
        kind: symbol_kind_name(symbol.kind),
        range: store.range(uri, protocol_range, encoding, warnings),
        selection_range: store.range(uri, protocol_selection_range, encoding, warnings),
        protocol_range,
        protocol_selection_range,
        children: symbol
            .children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|child| symbol_report(child, store, uri, encoding, warnings))
            .collect(),
    }
}

/// The LSP `SymbolKind` names, lowercase first letter (`enumMember`).
pub(crate) fn symbol_kind_name(kind: lsp_types::SymbolKind) -> String {
    let number = serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    symbol_kind_name_of(number)
}

pub(crate) fn symbol_kind_name_of(number: i64) -> String {
    let name = match number {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enumMember",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "typeParameter",
        _ => return format!("unknown({number})"),
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_kinds_are_stable_names() {
        assert_eq!(symbol_kind_name_of(5), "class");
        assert_eq!(symbol_kind_name_of(22), "enumMember");
        assert_eq!(symbol_kind_name_of(99), "unknown(99)");
    }

    #[test]
    fn hover_shapes_normalize_to_one_pair() {
        let plain = hover_contents(lsp_types::HoverContents::Scalar(
            lsp_types::MarkedString::String("hi".to_owned()),
        ));
        assert_eq!(plain.kind, "plaintext");
        assert_eq!(plain.value, "hi");
        let markdown = hover_contents(lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: "**hi**".to_owned(),
        }));
        assert_eq!(markdown.kind, "markdown");
    }
}
