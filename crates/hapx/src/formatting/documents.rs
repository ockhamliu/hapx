// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! File-type classification for formatting.
//!
//! The backend is chosen from the file name alone. A document is never parsed
//! to decide what it is: a malformed `.json5` is still a configuration document
//! (and will fail in its backend), and a `.ets` file is still ArkTS even when
//! it does not parse. This keeps discovery pure and independent of semantic
//! analysis.
//!
//! Extension matching is ASCII case-insensitive and fixed: `.ETS`, `.Json5`
//! and `.XML` classify exactly like their lower-case spellings. Only the final
//! extension matters, so `.d.ets` is ArkTS and `.d.ts` is TypeScript.

use std::{ffi::OsStr, path::Path};

use hapx_format::FormatOptions;

/// The formatter backend a planned document is dispatched to.
///
/// The variants name the backend ownership boundary, not a language: ArkTS,
/// TypeScript and JavaScript share the source backend; JSON, JSON5 and JSONC
/// share the configuration backend; XML has its own lossless backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatBackend {
    /// `.ets`, `.d.ets`, `.ts`, `.d.ts`, `.js`.
    Source,
    /// `.json`, `.json5`, `.jsonc`.
    Configuration,
    /// `.xml`.
    Xml,
}

/// A supported document type.
///
/// The declaration-file forms do not need separate variants: `.d.ets` shares
/// its source form's kind ([`DocumentKind::ArkTs`] or
/// [`DocumentKind::EtsStatic`]), and `.d.ts` shares [`DocumentKind::TypeScript`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocumentKind {
    /// HarmonyOS ArkTS source (`.ets`, `.d.ets`).
    ArkTs,
    /// Static ETS source (`.ets`, `.d.ets`) explicitly selected by `--lang ets-static`
    /// or by the project's `arkTSVersion: "1.2"` declaration.
    EtsStatic,
    /// TypeScript source (`.ts`, `.d.ts`).
    TypeScript,
    /// JavaScript source (`.js`).
    JavaScript,
    /// Strict JSON configuration (`.json`).
    Json,
    /// JSON5 configuration (`.json5`).
    Json5,
    /// JSON with comments (`.jsonc`).
    Jsonc,
    /// XML resource or configuration (`.xml`).
    Xml,
}

impl DocumentKind {
    /// Classify a file name by its final ASCII-case-insensitive extension.
    ///
    /// Returns `None` for every other file, including non-UTF-8 names.
    pub fn from_file_name(name: &OsStr) -> Option<Self> {
        let extension = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "ets" => Some(Self::ArkTs),
            "ts" => Some(Self::TypeScript),
            "js" => Some(Self::JavaScript),
            "json" => Some(Self::Json),
            "json5" => Some(Self::Json5),
            "jsonc" => Some(Self::Jsonc),
            "xml" => Some(Self::Xml),
            _ => None,
        }
    }

    /// The document kind after an explicit `.ets` grammar selection.
    ///
    /// Only an ArkTS document moves: `ets-static` selects the explicit static
    /// ETS format mode, and `arkts` forces ordinary ArkTS 1.1. TypeScript and
    /// JavaScript keep their own grammar whatever the flag says. `None` keeps
    /// the existing extension-derived result, which is ArkTS 1.1 for `.ets`.
    pub fn in_language_mode(self, mode: Option<arkts_lsp::syntax::LanguageMode>) -> Self {
        match (self, mode) {
            (Self::ArkTs, Some(arkts_lsp::syntax::LanguageMode::EtsStatic)) => Self::EtsStatic,
            (Self::EtsStatic, Some(arkts_lsp::syntax::LanguageMode::ArkTs)) => Self::ArkTs,
            _ => self,
        }
    }

    /// The backend that owns this document kind.
    pub fn backend(self) -> FormatBackend {
        match self {
            Self::ArkTs | Self::EtsStatic | Self::TypeScript | Self::JavaScript => {
                FormatBackend::Source
            }
            Self::Json | Self::Json5 | Self::Jsonc => FormatBackend::Configuration,
            Self::Xml => FormatBackend::Xml,
        }
    }

    /// The stable, lowercase file-extension spelling used in messages.
    pub fn extension(self) -> &'static str {
        match self {
            Self::ArkTs | Self::EtsStatic => "ets",
            Self::TypeScript => "ts",
            Self::JavaScript => "js",
            Self::Json => "json",
            Self::Json5 => "json5",
            Self::Jsonc => "jsonc",
            Self::Xml => "xml",
        }
    }
}

/// The corpus-fixed options for one document kind.
///
/// The values are owned by the backends and their versioned DevEco corpus;
/// this function only routes a plan's kind to the one default its formatter
/// consumes. froze the field, and this is the single place it is
/// filled, so `hapx fmt`, the LSP and the backends cannot invent different
/// indentation or line width values.
pub fn default_format_options(kind: DocumentKind) -> FormatOptions {
    match kind {
        DocumentKind::ArkTs | DocumentKind::EtsStatic | DocumentKind::TypeScript => {
            arkts_format::default_options()
        }
        // `arkts-format` documents that JavaScript callers pass four spaces;
        // the committed corpus records the same value.
        DocumentKind::JavaScript => FormatOptions {
            indent_width: 4,
            ..arkts_format::default_options()
        },
        DocumentKind::Json | DocumentKind::Json5 | DocumentKind::Jsonc => {
            hapx_config::ConfigFormatOptions::deveco().format
        }
        DocumentKind::Xml => hapx_format::xml::default_options(),
    }
}
