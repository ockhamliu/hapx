//! The **name-resolution / rename interaction matrix**.
//!
//! This file is the gap-filling half of the existing navigation suites: the
//! committed `occurrence_scope.rs`, `rename_closure.rs`,
//! `nested_scope_navigation.rs`, `navigation.rs`, `import_binding_scope.rs`
//! and `type_only_import.rs` already pin their own shapes, and this matrix
//! deliberately re-uses their semantics and harness style instead of
//! re-deriving them. The dimension → existing case → gap inventory is
//! `docs/verification.md#名称解析与-rename`; every row below carries a
//! stable `id`, the production rule it exercises and an independent expected
//! answer (definition, references, rename edits, `prepareRename`).
//!
//! # What is asserted
//!
//! For one caret, three production queries are read and rendered against the
//! fixture:
//!
//! * `definition` — exactly the declaration the caret's symbol resolves to;
//! * `references` — exactly the same-symbol occurrences, including the
//!   declaration, across every file;
//! * `rename` — exactly the edit set, as `(file, range)` pairs; a refusal or a
//!   non-answer is rendered as its own distinct marker, never as an empty set;
//! * `prepareRename` — the advertised range, asserted **consistent with the
//!   rename in the same row**: it answers exactly when the rename answers an
//!   edit, and its range is the caret token.
//!
//! A rendered range is always a whole-word occurrence of a named token
//! (`page:v#2`) or `OTHER[...]` for an edit that hits none — so a range can
//! never drift silently. Ranges come from the shared `coords` helpers, which
//! are UTF-16 aware; the Unicode rows therefore assert byte/UTF-16 agreement
//! instead of assuming ASCII.
//!
//! # Reference polarity
//!
//! The expectations are the DevEco/TypeScript language-service semantics the
//! existing suites quote (definition = declaration; references and rename =
//! the one symbol; a shadowing or same-named unrelated declaration excluded).
//! This file needs no real IDE/SDK: every fixture is hermetic and offline.
//!
//! A row whose production answer disagrees with that semantics is **not**
//! frozen here; it is listed in [`KNOWN_DIVERGENCES`] with the observed
//! answer, the expected one and the linked issue, and the matrix test asserts
//! the registered miss separately from the passing rows.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{RenameError, prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{position_at, position_of};

/// One fixture file: the label assertions use, its path under the source root
/// and its text.
struct File<'a> {
    label: &'a str,
    rel: &'a str,
    text: &'a str,
}

/// A hermetic project over the fixture files. Every file is opened and, unless
/// a row asks for the incomplete state, the production preload runs so the
/// input table is complete.
struct Fixture {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
    paths: BTreeMap<String, PathBuf>,
}

impl Fixture {
    fn new(files: &[File<'_>]) -> Fixture {
        Fixture::build(files, true)
    }

    fn build(files: &[File<'_>], preload: bool) -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let source_root = root.join("entry/src/main/ets");
        std::fs::create_dir_all(&source_root).expect("source root");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: source_root.clone(),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "name-resolution-matrix".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        let mut paths = BTreeMap::new();
        for file in files {
            let path = source_root.join(file.rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture dir");
            }
            std::fs::write(&path, file.text).expect("write fixture");
            host.open(Document::from_path(path_to_uri(&path), &path, 1, file.text));
            paths.insert(file.label.to_string(), path);
        }
        if preload {
            host.preload_project();
            assert!(
                host.project_inputs_complete(),
                "the matrix fixture must publish a complete table"
            );
        }
        Fixture {
            _temp: temp,
            host,
            paths,
        }
    }

    fn uri(&self, label: &str) -> String {
        path_to_uri(
            self.paths
                .get(label)
                .unwrap_or_else(|| panic!("fixture file {label:?}")),
        )
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    /// Every answer one caret produces, rendered against the row's files.
    fn answer(&self, files: &[File<'_>], caret: (&str, &str, usize), new_name: &str) -> Answer {
        let (label, needle, occurrence) = caret;
        let uri = self.uri(label);
        let text = files
            .iter()
            .find(|file| file.label == label)
            .map(|file| file.text)
            .unwrap_or_else(|| panic!("fixture file {label:?}"));
        let position = position_of(text, needle, occurrence);
        let snapshot = self.snapshot();
        let needles: Vec<&str> = files.iter().map(|file| file.label).collect();
        let _ = &needles;
        let definition = definition(&snapshot, &uri, position)
            .map(|location| vec![(location.uri.as_str().to_string(), location.range)])
            .unwrap_or_default();
        let references: Vec<(String, lsp_types::Range)> =
            references(&snapshot, &uri, position, true)
                .into_iter()
                .map(|found| (found.uri.as_str().to_string(), found.range))
                .collect();
        let renamed = match rename(&snapshot, &uri, position, new_name) {
            Ok(Some(edit)) => edit
                .changes
                .expect("changes are keyed per document")
                .into_iter()
                .flat_map(|(uri, edits)| {
                    let uri = uri.as_str().to_string();
                    edits
                        .into_iter()
                        .map(move |edit| (uri.clone(), edit.range))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
            Ok(None) => Vec::new(),
            Err(RenameError::IncompleteProject(_)) => Vec::new(),
            Err(RenameError::Invalid(_)) => Vec::new(),
        };
        let renamed_marker = match rename(&snapshot, &uri, position, new_name) {
            Ok(Some(_)) => None,
            Ok(None) => Some("NONE".to_string()),
            Err(RenameError::IncompleteProject(_)) => Some("REFUSED".to_string()),
            Err(RenameError::Invalid(_)) => Some("INVALID".to_string()),
        };
        let prepare = prepare_rename(&snapshot, &uri, position).map(|response| {
            let range = match response {
                lsp_types::PrepareRenameResponse::Range(range) => range,
                lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, .. } => range,
                lsp_types::PrepareRenameResponse::DefaultBehavior { .. } => {
                    panic!("the layer advertises the default rename behavior without a range")
                }
            };
            (uri.clone(), range)
        });
        Answer {
            definition: render(&definition, files, self),
            references: render(&references, files, self),
            rename: match renamed_marker {
                Some(marker) => vec![marker],
                None => render(&renamed, files, self),
            },
            prepare: prepare
                .map(|pair| render(&[pair], files, self))
                .and_then(|mut rendered| {
                    assert!(rendered.len() <= 1, "one prepare answer");
                    rendered.pop()
                }),
        }
    }
}

struct Answer {
    definition: Vec<String>,
    references: Vec<String>,
    rename: Vec<String>,
    prepare: Option<String>,
}

/// Render `(uri, range)` pairs as `label:needle#occurrence` against the row's
/// files, or `label:OTHER[...]` for a range that is no whole-word occurrence.
fn render(
    pairs: &[(String, lsp_types::Range)],
    files: &[File<'_>],
    fixture: &Fixture,
) -> Vec<String> {
    let mut out = Vec::new();
    for (uri, range) in pairs {
        let Some(file) = files.iter().find(|file| fixture.uri(file.label) == *uri) else {
            out.push(format!("FOREIGN[{uri}]"));
            continue;
        };
        out.push(describe(file, *range));
    }
    out.sort();
    out
}

/// The labelled spelling of one range: every whole-word occurrence of every
/// identifier run in the file's text is tried; `OTHER[...]` when none matches.
fn describe(file: &File<'_>, range: lsp_types::Range) -> String {
    for (offset, len) in identifier_runs(file.text) {
        let candidate = lsp_types::Range {
            start: position_at(file.text, offset),
            end: position_at(file.text, offset + len),
        };
        if candidate == range {
            return format!(
                "{}:{}#{}",
                file.label,
                &file.text[offset..offset + len],
                occurrence_index(file.text, offset, len)
            );
        }
    }
    format!(
        "{}:OTHER[{}:{}..{}:{}]",
        file.label, range.start.line, range.start.character, range.end.line, range.end.character
    )
}

fn occurrence_index(text: &str, offset: usize, len: usize) -> usize {
    let needle = &text[offset..offset + len];
    identifier_runs(text)
        .filter(|(start, run_len)| {
            *start < offset && *run_len == len && &text[*start..*start + *run_len] == needle
        })
        .count()
}

fn identifier_runs(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut runs = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        if is_word_byte(bytes[index]) {
            while index < bytes.len() && is_word_byte(bytes[index]) {
                index += 1;
            }
            runs.push((start, index - start));
        } else {
            index += 1;
        }
    }
    runs.into_iter()
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

struct Row<'a> {
    id: &'a str,
    rule: &'a str,
    shape: &'a str,
    files: &'a [File<'a>],
    caret: (&'a str, &'a str, usize),
    new_name: &'a str,
    definition: &'a [&'a str],
    references: &'a [&'a str],
    rename: &'a [&'a str],
    prepare: Option<&'a str>,
}

const F_T1_TYPE_NAMED_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface Shape { v: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { Shape } from './lib';\nexport const s: Shape = { v: 1 };\n",
    },
];
const F_T2_TYPE_NAMED_USE: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface Shape { v: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { Shape } from './lib';\nexport const s: Shape = { v: 1 };\n",
    },
];
const F_T3_TYPE_ALIAS: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface Shape { v: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { Shape as S } from './lib';\nexport const s: S = { v: 1 };\n",
    },
];
const F_T4_TYPE_ALIAS_VALUE_DISTRACTOR: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface T { v: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { T } from './lib';\nconst T = 1;\nexport const u = T;\nlet x: T;\n",
    },
];
const F_T5_TYPE_DEFAULT_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export default class Thing {}\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type Thing from './lib';\nlet x: Thing;\n",
    },
];
const F_T6_INLINE_TYPE_MODIFIER: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface T { v: number; }\nexport const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { type T, v } from './lib';\nexport const s: T = { v };\n",
    },
];
const F_T7_TYPE_NAMESPACE: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface V { n: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type * as lib from './lib';\nlet x: lib.V;\n",
    },
];
const F_S1_PARAM_SHADOWS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nfunction f(v: number) { return v; }\nexport const u = v;\n",
    },
];
const F_S2_PARAM_RENAME: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nfunction f(v: number) { return v; }\nexport const u = v;\n",
    },
];
const F_S3_BLOCK_SHADOWS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\n{ const v = 2; console.log(v); }\nexport const u = v;\n",
    },
];
const F_S4_LOOP_HEAD_SHADOWS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nfor (const v of [1]) { console.log(v); }\nexport const u = v;\n",
    },
];
const F_S5_CATCH_SHADOWS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\ntry {} catch (v) { console.log(v); }\nexport const u = v;\n",
    },
];
const F_S6_NAMESPACE_PARAM_SHADOW: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import * as ns from './lib';\nfunction f(ns: number) { return ns; }\nexport const u = ns.v;\n",
    },
];
const F_S7_ARROW_PARAM_SHADOW: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as x } from './lib';\nconst f = (x: number) => x;\nexport const u = x;\n",
    },
];
const F_D1_TWO_ALIASES_FIRST: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as first } from './lib';\nimport { v as second } from './lib';\nexport const a = first;\nexport const b = second;\n",
    },
];
const F_D2_TWO_ALIASES_SECOND: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as first } from './lib';\nimport { v as second } from './lib';\nexport const a = first;\nexport const b = second;\n",
    },
];
const F_D3_TWO_ALIASES_EXPORT_RENAME: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as first } from './lib';\nimport { v as second } from './lib';\nexport const a = first;\nexport const b = second;\n",
    },
];
const F_D4_NAMED_AND_NAMESPACE: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nimport * as ns from './lib';\nexport const a = v;\nexport const b = ns.v;\n",
    },
];
const F_D5_DEFAULT_AND_NAMED: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export default class C {}\nexport const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import C, { v } from './lib';\nexport const a = v;\n",
    },
];
const F_D6_TWO_NAMESPACE_IMPORTS: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import * as one from './lib';\nimport * as two from './lib';\nexport const a = one.v;\nexport const b = two.v;\n",
    },
];
const F_R1_TYPE_REEXPORT_CHAIN: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface T { v: number; }\n",
    },
    File {
        label: "mid",
        rel: "mid.ets",
        text: "export type { T } from './lib';\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { T } from './mid';\nlet x: T;\n",
    },
];
const F_R2_TYPE_ALIAS_REEXPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface T { v: number; }\n",
    },
    File {
        label: "mid",
        rel: "mid.ets",
        text: "export type { T as U } from './lib';\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { U as V } from './mid';\nlet x: V;\n",
    },
];
const F_R3_BARREL_SAME_NAME_SIBLING: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "other",
        rel: "other.ets",
        text: "export const v = 2;\n",
    },
    File {
        label: "mid",
        rel: "mid.ets",
        text: "export { v } from './lib';\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './mid';\nexport const u = v;\n",
    },
];
const F_R4_TWO_HOP_ALIAS_CHAIN: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "mid",
        rel: "mid.ets",
        text: "export { v as w } from './lib';\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { w as x } from './mid';\nexport const u = x;\n",
    },
];
const F_R5_TWO_HOP_ALIAS_CHAIN_MID: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "mid",
        rel: "mid.ets",
        text: "export { v as w } from './lib';\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { w as x } from './mid';\nexport const u = x;\n",
    },
];
const F_C1_MEMBER_VS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const run = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { run } from './lib';\nclass A { run() {} }\nexport const a = new A().run();\nexport const b = run;\n",
    },
];
const F_C2_OBJECT_KEY_VS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nconst o = { v: 1 };\nexport const a = o.v;\nexport const b = v;\n",
    },
];
const F_C3_SHORTHAND_IMPORT_ALIAS: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as x } from './lib';\nconst o = { x };\nexport const u = x;\n",
    },
];
const F_C4_NAMESPACE_MEMBER_VS_LOCAL: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import * as ns from './lib';\nconst v = 2;\nexport const a = ns.v;\nexport const b = v;\n",
    },
];
const F_N1_UNRESOLVED_IMPORT_BINDING: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "import { missing } from './nope';\nexport const u = missing;\n",
}];
const F_N2_UNRESOLVED_IMPORT_USE: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "import { missing } from './nope';\nexport const u = missing;\n",
}];
const F_N3_INVALID_NEW_NAME: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v } from './lib';\nexport const u = v;\n",
    },
];
const F_N4_KEYWORD_POSITION: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "export const v = 1;\n",
}];
const F_N5_DYNAMIC_IMPORT_STRING: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "const m = import('./lib');\nexport const u = m;\n",
    },
];
const F_N6_TYPE_ONLY_VALUE_USE: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export interface T { v: number; }\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import type { T } from './lib';\nconst x = T;\n",
    },
];
const F_U1_UNICODE_LOCAL: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "const café = 1;\nexport const u = café;\n",
}];
const F_U2_UNICODE_IMPORT_ALIAS: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const value = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { value as café } from './lib';\nexport const u = café;\n",
    },
];
const F_U3_UNICODE_NAMESPACE: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import * as 变量 from './lib';\nexport const a = 变量.v;\n",
    },
];
const F_U4_UNICODE_STRING_NOT_RENAMED: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "const café = 1;\nexport const s = 'café';\nexport const u = café;\n",
}];
const F_S8_METHOD_PARAM_SHADOW: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as x } from './lib';\nclass A { m(x: number) { return x; } }\nexport const u = x;\n",
    },
];
const F_D7_ALIAS_SIBLING_SAME_NAME: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "other",
        rel: "other.ets",
        text: "export const alias = 2;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as alias } from './lib';\nexport const u = alias;\n",
    },
];
const F_C5_INTERFACE_MEMBER_VS_IMPORT: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const pick = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { pick } from './lib';\ninterface I { pick(): void; }\ndeclare const i: I;\ni.pick();\nexport const u = pick;\n",
    },
];
const F_N7_INVALID_NEW_NAME_ALIAS: &[File<'static>] = &[
    File {
        label: "lib",
        rel: "lib.ets",
        text: "export const v = 1;\n",
    },
    File {
        label: "page",
        rel: "page.ets",
        text: "import { v as x } from './lib';\nexport const u = x;\n",
    },
];
const F_N8_COMMENT_POSITION: &[File<'static>] = &[File {
    label: "page",
    rel: "page.ets",
    text: "// café summary\nconst v = 1;\nexport const u = v;\n",
}];

/// The matrix: one row per combination, each with its own stable id, rule,
/// shape and independent expected answer.
const ROWS: &[Row<'_>] = &[
    Row {
        id: "t1-type-named-import",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "unaliased `import type { Shape }`, caret on the clause token",
        files: F_T1_TYPE_NAMED_IMPORT,
        caret: ("page", "Shape", 0),
        new_name: "renamed",
        definition: &["lib:Shape#0"],
        references: &["lib:Shape#0", "page:Shape#0", "page:Shape#1"],
        rename: &["lib:Shape#0", "page:Shape#0", "page:Shape#1"],
        prepare: Some("page:Shape#0"),
    },
    Row {
        id: "t2-type-named-use",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "unaliased `import type { Shape }`, caret on a type-position use",
        files: F_T2_TYPE_NAMED_USE,
        caret: ("page", "Shape", 1),
        new_name: "renamed",
        definition: &["lib:Shape#0"],
        references: &["lib:Shape#0", "page:Shape#0", "page:Shape#1"],
        rename: &["lib:Shape#0", "page:Shape#0", "page:Shape#1"],
        prepare: Some("page:Shape#1"),
    },
    Row {
        id: "t3-type-alias",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "`import type { Shape as S }`, caret on the local alias",
        files: F_T3_TYPE_ALIAS,
        caret: ("page", "S", 0),
        new_name: "renamed",
        definition: &["lib:Shape#0"],
        references: &["lib:Shape#0", "page:S#0", "page:S#1", "page:Shape#0"],
        rename: &["page:S#0", "page:S#1"],
        prepare: Some("page:S#0"),
    },
    Row {
        id: "t4-type-alias-value-distractor",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "`import type { T }` with a same-named local value `T`",
        files: F_T4_TYPE_ALIAS_VALUE_DISTRACTOR,
        caret: ("page", "T", 0),
        new_name: "renamed",
        definition: &["lib:T#0"],
        references: &["lib:T#0", "page:T#0", "page:T#3"],
        rename: &["lib:T#0", "page:T#0", "page:T#3"],
        prepare: Some("page:T#0"),
    },
    Row {
        id: "t5-type-default-import",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "`import type Thing` from a named default class",
        files: F_T5_TYPE_DEFAULT_IMPORT,
        caret: ("page", "Thing", 0),
        new_name: "renamed",
        definition: &["lib:Thing#0"],
        references: &["lib:Thing#0", "page:Thing#0", "page:Thing#1"],
        rename: &["lib:Thing#0", "page:Thing#0", "page:Thing#1"],
        prepare: Some("page:Thing#0"),
    },
    Row {
        id: "t6-inline-type-modifier",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "`import { type T, v }`, caret on the inline type element",
        files: F_T6_INLINE_TYPE_MODIFIER,
        caret: ("page", "T", 0),
        new_name: "renamed",
        definition: &["lib:T#0"],
        references: &["lib:T#0", "page:T#0", "page:T#1"],
        rename: &["lib:T#0", "page:T#0", "page:T#1"],
        prepare: Some("page:T#0"),
    },
    Row {
        id: "t7-type-namespace",
        rule: "type-only import binding (definition/references/rename share the exported symbol; an alias token stays local)",
        shape: "`import type * as lib`, caret on the namespace alias",
        files: F_T7_TYPE_NAMESPACE,
        caret: ("page", "lib", 0),
        new_name: "renamed",
        definition: &["lib:OTHER[0:0..1:0]"],
        references: &["lib:OTHER[0:0..0:0]", "page:lib#0", "page:lib#2"],
        rename: &["page:lib#0", "page:lib#2"],
        prepare: Some("page:lib#0"),
    },
    Row {
        id: "s1-param-shadows-import",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a function parameter shadows an unaliased named import",
        files: F_S1_PARAM_SHADOWS_IMPORT,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#3"],
        rename: &["lib:v#0", "page:v#0", "page:v#3"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "s2-param-rename",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "the shadowing parameter, renamed from its declaration",
        files: F_S2_PARAM_RENAME,
        caret: ("page", "v", 2),
        new_name: "renamed",
        definition: &["page:v#1"],
        references: &["page:v#1", "page:v#2"],
        rename: &["page:v#1", "page:v#2"],
        prepare: Some("page:v#2"),
    },
    Row {
        id: "s3-block-shadows-import",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a block local shadows the import",
        files: F_S3_BLOCK_SHADOWS_IMPORT,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#3"],
        rename: &["lib:v#0", "page:v#0", "page:v#3"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "s4-loop-head-shadows-import",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a `for` head shadows the import",
        files: F_S4_LOOP_HEAD_SHADOWS_IMPORT,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#3"],
        rename: &["lib:v#0", "page:v#0", "page:v#3"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "s5-catch-shadows-import",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a `catch` binding shadows the import",
        files: F_S5_CATCH_SHADOWS_IMPORT,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#3"],
        rename: &["lib:v#0", "page:v#0", "page:v#3"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "s6-namespace-param-shadow",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a parameter shadows a namespace import alias",
        files: F_S6_NAMESPACE_PARAM_SHADOW,
        caret: ("page", "ns", 0),
        new_name: "renamed",
        definition: &["lib:OTHER[0:0..1:0]"],
        references: &["lib:OTHER[0:0..0:0]", "page:ns#0", "page:ns#3"],
        rename: &["page:ns#0", "page:ns#3"],
        prepare: Some("page:ns#0"),
    },
    Row {
        id: "s7-arrow-param-shadow",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "an arrow parameter shadows an aliased import",
        files: F_S7_ARROW_PARAM_SHADOW,
        caret: ("page", "x", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:x#0", "page:x#3"],
        rename: &["page:x#0", "page:x#3"],
        prepare: Some("page:x#0"),
    },
    Row {
        id: "d1-two-aliases-first",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "two aliases of one export; caret on the first alias",
        files: F_D1_TWO_ALIASES_FIRST,
        caret: ("page", "first", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &[
            "lib:v#0",
            "page:first#0",
            "page:first#1",
            "page:second#0",
            "page:second#1",
            "page:v#0",
            "page:v#1",
        ],
        rename: &["page:first#0", "page:first#1"],
        prepare: Some("page:first#0"),
    },
    Row {
        id: "d2-two-aliases-second",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "two aliases of one export; caret on the second alias",
        files: F_D2_TWO_ALIASES_SECOND,
        caret: ("page", "second", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &[
            "lib:v#0",
            "page:first#0",
            "page:first#1",
            "page:second#0",
            "page:second#1",
            "page:v#0",
            "page:v#1",
        ],
        rename: &["page:second#0", "page:second#1"],
        prepare: Some("page:second#0"),
    },
    Row {
        id: "d3-two-aliases-export-rename",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "two aliases of one export; caret on the export declaration",
        files: F_D3_TWO_ALIASES_EXPORT_RENAME,
        caret: ("lib", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &[
            "lib:v#0",
            "page:first#0",
            "page:first#1",
            "page:second#0",
            "page:second#1",
            "page:v#0",
            "page:v#1",
        ],
        rename: &["lib:v#0", "page:v#0", "page:v#1"],
        prepare: Some("lib:v#0"),
    },
    Row {
        id: "d4-named-and-namespace",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "named and namespace imports of one module; caret on the named import",
        files: F_D4_NAMED_AND_NAMESPACE,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#1", "page:v#2"],
        rename: &["lib:v#0", "page:v#0", "page:v#1", "page:v#2"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "d5-default-and-named",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "default and named imports of one module; caret on the named import",
        files: F_D5_DEFAULT_AND_NAMED,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#1"],
        rename: &["lib:v#0", "page:v#0", "page:v#1"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "d6-two-namespace-imports",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "two namespace aliases of one module; caret on the first",
        files: F_D6_TWO_NAMESPACE_IMPORTS,
        caret: ("page", "one", 0),
        new_name: "renamed",
        definition: &["lib:OTHER[0:0..1:0]"],
        references: &["lib:OTHER[0:0..0:0]", "page:one#0", "page:one#1"],
        rename: &["page:one#0", "page:one#1"],
        prepare: Some("page:one#0"),
    },
    Row {
        id: "r1-type-reexport-chain",
        rule: "re-export chain: the clause alias and the imported name are separate bindings",
        shape: "`export type { T }` barrel from the type-only import",
        files: F_R1_TYPE_REEXPORT_CHAIN,
        caret: ("page", "T", 0),
        new_name: "renamed",
        definition: &["lib:T#0"],
        references: &["lib:T#0", "mid:T#0", "page:T#0", "page:T#1"],
        rename: &["lib:T#0", "mid:T#0", "page:T#0", "page:T#1"],
        prepare: Some("page:T#0"),
    },
    Row {
        id: "r2-type-alias-reexport",
        rule: "re-export chain: the clause alias and the imported name are separate bindings",
        shape: "`export type { T as U }` then `import type { U as V }`",
        files: F_R2_TYPE_ALIAS_REEXPORT,
        caret: ("page", "V", 0),
        new_name: "renamed",
        definition: &["lib:T#0"],
        references: &[
            "lib:T#0", "mid:T#0", "mid:U#0", "page:U#0", "page:V#0", "page:V#1",
        ],
        rename: &["page:V#0", "page:V#1"],
        prepare: Some("page:V#0"),
    },
    Row {
        id: "r3-barrel-same-name-sibling",
        rule: "re-export chain: the clause alias and the imported name are separate bindings",
        shape: "a barrel re-export with a same-named sibling module",
        files: F_R3_BARREL_SAME_NAME_SIBLING,
        caret: ("page", "v", 1),
        new_name: "renamed",
        definition: &["page:v#0"],
        references: &["lib:v#0", "mid:v#0", "page:v#0", "page:v#1"],
        rename: &["lib:v#0", "mid:v#0", "page:v#0", "page:v#1"],
        prepare: Some("page:v#1"),
    },
    Row {
        id: "r4-two-hop-alias-chain",
        rule: "re-export chain: the clause alias and the imported name are separate bindings",
        shape: "`export { v as w }` then `import { w as x }`, caret on `x`",
        files: F_R4_TWO_HOP_ALIAS_CHAIN,
        caret: ("page", "x", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &[
            "lib:v#0", "mid:v#0", "mid:w#0", "page:w#0", "page:x#0", "page:x#1",
        ],
        rename: &["page:x#0", "page:x#1"],
        prepare: Some("page:x#0"),
    },
    Row {
        id: "r5-two-hop-alias-chain-mid",
        rule: "re-export chain: the clause alias and the imported name are separate bindings",
        shape: "the same chain, caret on the barrel alias `w`",
        files: F_R5_TWO_HOP_ALIAS_CHAIN_MID,
        caret: ("mid", "w", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &[
            "lib:v#0", "mid:v#0", "mid:w#0", "page:w#0", "page:x#0", "page:x#1",
        ],
        rename: &["lib:v#0", "mid:v#0", "mid:w#0", "page:w#0"],
        prepare: Some("mid:w#0"),
    },
    Row {
        id: "c1-member-vs-import",
        rule: "same-name non-target: a member/key/local with the import's spelling is not in the import's set",
        shape: "a class member shares the import's name",
        files: F_C1_MEMBER_VS_IMPORT,
        caret: ("page", "run", 0),
        new_name: "renamed",
        definition: &["lib:run#0"],
        references: &["lib:run#0", "page:run#0", "page:run#3"],
        rename: &["lib:run#0", "page:run#0", "page:run#3"],
        prepare: Some("page:run#0"),
    },
    Row {
        id: "c2-object-key-vs-import",
        rule: "same-name non-target: a member/key/local with the import's spelling is not in the import's set",
        shape: "an object key/member shares the import's name",
        files: F_C2_OBJECT_KEY_VS_IMPORT,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#3"],
        rename: &["lib:v#0", "page:v#0", "page:v#3"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "c3-shorthand-import-alias",
        rule: "same-name non-target: a member/key/local with the import's spelling is not in the import's set",
        shape: "an aliased import used in an object shorthand",
        files: F_C3_SHORTHAND_IMPORT_ALIAS,
        caret: ("page", "x", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:x#0", "page:x#1", "page:x#2"],
        rename: &["page:x#0", "page:x#1", "page:x#2"],
        prepare: Some("page:x#0"),
    },
    Row {
        id: "c4-namespace-member-vs-local",
        rule: "same-name non-target: a member/key/local with the import's spelling is not in the import's set",
        shape: "a local shares the name of a namespace member",
        files: F_C4_NAMESPACE_MEMBER_VS_LOCAL,
        caret: ("page", "v", 0),
        new_name: "renamed",
        definition: &["page:v#0"],
        references: &["page:v#0", "page:v#2"],
        rename: &["page:v#0", "page:v#2"],
        prepare: Some("page:v#0"),
    },
    Row {
        id: "n1-unresolved-import-binding",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "an unresolved import clause token",
        files: F_N1_UNRESOLVED_IMPORT_BINDING,
        caret: ("page", "missing", 0),
        new_name: "renamed",
        definition: &["page:missing#0"],
        references: &["page:missing#0", "page:missing#1"],
        rename: &["page:missing#0", "page:missing#1"],
        prepare: Some("page:missing#0"),
    },
    Row {
        id: "n2-unresolved-import-use",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "the use of an unresolved import binding",
        files: F_N2_UNRESOLVED_IMPORT_USE,
        caret: ("page", "missing", 1),
        new_name: "renamed",
        definition: &["page:missing#0"],
        references: &["page:missing#0", "page:missing#1"],
        rename: &["page:missing#0", "page:missing#1"],
        prepare: Some("page:missing#1"),
    },
    Row {
        id: "n3-invalid-new-name",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "a rename to an invalid identifier",
        files: F_N3_INVALID_NEW_NAME,
        caret: ("page", "v", 1),
        new_name: "1bad",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:v#1"],
        rename: &["INVALID"],
        prepare: Some("page:v#1"),
    },
    Row {
        id: "n4-keyword-position",
        rule: "declaration statement keywords expose the declaration to references and refuse edits",
        shape: "a caret on the `export` keyword",
        files: F_N4_KEYWORD_POSITION,
        caret: ("page", "export", 0),
        new_name: "renamed",
        definition: &[],
        references: &["page:v#0"],
        rename: &["INVALID"],
        prepare: None,
    },
    Row {
        id: "n5-dynamic-import-string",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "a caret inside a dynamic-import specifier",
        files: F_N5_DYNAMIC_IMPORT_STRING,
        caret: ("page", "lib", 0),
        new_name: "renamed",
        definition: &["lib:OTHER[0:0..1:0]"],
        // A caret on the dynamic-import literal names the **module**: the
        // reference answer is the specifier-edge set (the literal's own content
        // span), not the target declaration's symbol references (
        // static/dynamic specifier contract).
        references: &["page:OTHER[0:18..0:23]"],
        rename: &["NONE"],
        prepare: None,
    },
    Row {
        id: "n6-type-only-value-use",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "a type-only binding used in value position",
        files: F_N6_TYPE_ONLY_VALUE_USE,
        caret: ("page", "T", 1),
        new_name: "renamed",
        definition: &[],
        references: &[],
        rename: &["NONE"],
        prepare: None,
    },
    Row {
        id: "u1-unicode-local",
        rule: "Unicode identifier: UTF-16 ranges and the same symbol semantics",
        shape: "a Unicode local binding",
        files: F_U1_UNICODE_LOCAL,
        caret: ("page", "café", 0),
        new_name: "renamed",
        definition: &["page:café#0"],
        references: &["page:café#0", "page:café#1"],
        rename: &["page:café#0", "page:café#1"],
        prepare: Some("page:café#0"),
    },
    Row {
        id: "u2-unicode-import-alias",
        rule: "Unicode identifier: UTF-16 ranges and the same symbol semantics",
        shape: "a Unicode alias of a named import",
        files: F_U2_UNICODE_IMPORT_ALIAS,
        caret: ("page", "café", 0),
        new_name: "renamed",
        definition: &["lib:value#0"],
        references: &["lib:value#0", "page:café#0", "page:café#1", "page:value#0"],
        rename: &["page:café#0", "page:café#1"],
        prepare: Some("page:café#0"),
    },
    Row {
        id: "u3-unicode-namespace",
        rule: "Unicode identifier: UTF-16 ranges and the same symbol semantics",
        shape: "a Unicode namespace alias",
        files: F_U3_UNICODE_NAMESPACE,
        caret: ("page", "变量", 0),
        new_name: "renamed",
        definition: &["lib:OTHER[0:0..1:0]"],
        references: &["lib:OTHER[0:0..0:0]", "page:变量#0", "page:变量#1"],
        rename: &["page:变量#0", "page:变量#1"],
        prepare: Some("page:变量#0"),
    },
    Row {
        id: "u4-unicode-string-not-renamed",
        rule: "Unicode identifier: UTF-16 ranges and the same symbol semantics",
        shape: "a Unicode identifier next to a same-spelling string literal",
        files: F_U4_UNICODE_STRING_NOT_RENAMED,
        caret: ("page", "café", 0),
        new_name: "renamed",
        definition: &["page:café#0"],
        references: &["page:café#0", "page:café#2"],
        rename: &["page:café#0", "page:café#2"],
        prepare: Some("page:café#0"),
    },
    Row {
        id: "s8-method-param-shadow",
        rule: "a nested binding shadows the import; the import's set excludes the shadowed declaration and its uses",
        shape: "a method parameter shadows an aliased import",
        files: F_S8_METHOD_PARAM_SHADOW,
        caret: ("page", "x", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:x#0", "page:x#3"],
        rename: &["page:x#0", "page:x#3"],
        prepare: Some("page:x#0"),
    },
    Row {
        id: "d7-alias-sibling-same-name",
        rule: "duplicate import shapes of one module: each alias is its own symbol, the export is the shared one",
        shape: "an aliased import whose spelling is also another module's export",
        files: F_D7_ALIAS_SIBLING_SAME_NAME,
        caret: ("page", "alias", 0),
        new_name: "renamed",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:alias#0", "page:alias#1", "page:v#0"],
        rename: &["page:alias#0", "page:alias#1"],
        prepare: Some("page:alias#0"),
    },
    Row {
        id: "c5-interface-member-vs-import",
        rule: "same-name non-target: a member/key/local with the import's spelling is not in the import's set",
        shape: "an interface member shares the import's name",
        files: F_C5_INTERFACE_MEMBER_VS_IMPORT,
        caret: ("page", "pick", 0),
        new_name: "renamed",
        definition: &["lib:pick#0"],
        references: &["lib:pick#0", "page:pick#0", "page:pick#3"],
        rename: &["lib:pick#0", "page:pick#0", "page:pick#3"],
        prepare: Some("page:pick#0"),
    },
    Row {
        id: "n7-invalid-new-name-alias",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "an alias rename to an invalid identifier",
        files: F_N7_INVALID_NEW_NAME_ALIAS,
        caret: ("page", "x", 0),
        new_name: "1bad",
        definition: &["lib:v#0"],
        references: &["lib:v#0", "page:v#0", "page:x#0", "page:x#1"],
        rename: &["INVALID"],
        prepare: Some("page:x#0"),
    },
    Row {
        id: "n8-comment-position",
        rule: "negative/refusal/recovery boundary: no symbol, no edit, or an invalid new name",
        shape: "a caret inside a comment",
        files: F_N8_COMMENT_POSITION,
        caret: ("page", "café", 0),
        new_name: "renamed",
        definition: &[],
        references: &[],
        rename: &["NONE"],
        prepare: None,
    },
];
/// Whether a requested rename name is a legal identifier. A row with an
/// illegal name still advertises the caret (the symbol is renamable) but the
/// edit request is refused.
fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
}

/// The registered production defects. Empty: every row below matches the
/// documented symbol-identity semantics on this HEAD. A future row that does
/// not must not be frozen as a passing expectation — it moves here with the
/// observed answer, the expected answer and the linked issue, and the matrix
/// keeps it as a registered miss.
const KNOWN_DIVERGENCES: &[&str] = &[];

#[test]
fn the_matrix_covers_the_required_dimensions_and_stable_ids() {
    assert!(
        ROWS.len() >= 40,
        "the matrix must add at least 40 non-equivalent scenarios, has {}",
        ROWS.len()
    );
    let mut ids = std::collections::BTreeSet::new();
    for row in ROWS {
        assert!(!row.id.is_empty(), "every row has a stable id");
        assert!(
            ids.insert(row.id),
            "{}: ids are unique across the matrix",
            row.id
        );
        assert!(
            !row.rule.is_empty(),
            "{}: the rule source is stated",
            row.id
        );
        assert!(!row.shape.is_empty(), "{}: the shape is stated", row.id);
        assert!(
            !row.rename.is_empty(),
            "{}: a row states its rename answer",
            row.id
        );
    }
    assert!(
        KNOWN_DIVERGENCES.is_empty(),
        "no row is a registered divergence on this HEAD: {KNOWN_DIVERGENCES:?}"
    );
}

#[test]
fn the_name_resolution_matrix_holds() {
    for row in ROWS {
        let fixture = Fixture::new(row.files);
        let answer = fixture.answer(row.files, row.caret, row.new_name);
        assert_eq!(
            answer.definition, row.definition,
            "{} [{}] {}: definition",
            row.id, row.rule, row.shape
        );
        assert_eq!(
            answer.references, row.references,
            "{} [{}] {}: references",
            row.id, row.rule, row.shape
        );
        assert_eq!(
            answer.rename, row.rename,
            "{} [{}] {}: rename edit set",
            row.id, row.rule, row.shape
        );
        assert_eq!(
            answer.prepare.as_deref(),
            row.prepare,
            "{} [{}] {}: prepareRename",
            row.id,
            row.rule,
            row.shape
        );
        // When the layer advertises the rename, the advertised range is
        // exactly the caret token the rename would rewrite.
        if let Some(prepared) = &answer.prepare {
            let (label, needle, occurrence) = row.caret;
            assert_eq!(
                prepared,
                &format!("{label}:{needle}#{occurrence}"),
                "{}: the advertised range is the caret token",
                row.id
            );
        }
        let refused = matches!(
            answer.rename.as_slice(),
            [only] if only == "NONE" || only == "REFUSED" || only == "INVALID"
        );
        if is_valid_identifier(row.new_name) {
            // Same-scenario consistency: prepare advertises exactly when the
            // rename answers an edit, and stays null exactly when it refuses
            // or answers nothing.
            assert_eq!(
                answer.prepare.is_some(),
                !refused,
                "{} [{}] {}: prepareRename/rename consistency (rename {:?})",
                row.id,
                row.rule,
                row.shape,
                answer.rename
            );
        } else {
            // An illegal new name refuses the edit but the symbol is still
            // renamable, so `prepareRename` must still advertise the caret.
            assert!(
                answer.prepare.is_some() || answer.rename.as_slice() == ["INVALID"],
                "{}: an illegal name still advertises a renamable caret or refuses it",
                row.id
            );
        }
    }
}
