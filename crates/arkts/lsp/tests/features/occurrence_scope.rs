//! Occurrence scope: which tokens form one renamable symbol.
//!
//! Two behaviour families share that question — does a token join the occurrence
//! set its caret names? — and one file pins both so the contract reads at once.
//!
//! # Generic class headers and qualified names
//!
//! `R0-OCCURRENCE-SCOPE`: an anonymous generic header's type parameter must not
//! be a value occurrence. `class_header_type_spans` reads a class/struct header
//! off its flat token run and needs the declaration's name to find the
//! type-parameter list. A name search that took *the first identifier after the
//! keyword* would land on the first type parameter for an anonymous generic
//! header:
//!
//! ```text
//! const C = class<T> extends Box<T> { v!: T };
//!                ^ the name search must not stop here
//! ```
//!
//! `<T>` would then open no type span, so the parameter declaration became a
//! **value** occurrence and joined a same-named value's set: renaming `const T`
//! rewrote `class<renamed> extends Box<T> { v!: T }` but neither use, producing
//! TS 2304 on the heritage type argument and on `v!: T`. The declaration name is
//! therefore the first *significant* token after the keyword, and only when it
//! is an identifier: a header that opens on `<` has no name, so the
//! type-parameter list starts at the keyword. Named headers, the anonymous
//! both-clause headers, `struct` headers and the clause-less
//! `class implements {}` shape are unchanged.
//!
//! The parameter declaration is type syntax, so it can never join a same-named
//! value's occurrence set. Binding it so a rename at the declaration rewrites
//! every use is reached for **function and method** type parameters only, which
//! the binder already binds from `Item::signature`. Class, interface and
//! type-alias type parameters stay unbound —
//! [`class_and_interface_type_parameters_stay_unbound`] pins that residual:
//! `syntax::ast::Module` exposes no type-parameter information for
//! `parse_named_body_declaration`-parsed headers, and a type alias's names are
//! recorded but no scope consumes them.
//!
//! `R0-QUALIFIED-MEMBER-RESOLUTION`: a qualified name's rightmost segment must
//! not be looked up by bare name. `Navigation::anchor_target` reaches
//! `visible_declaration`, which matches on `symbol.name == name` alone, so
//! `ns.v`, `ns.g()`, `ns.T` and `extends ns.Base` would merge with a
//! module-level same-named binding. A **namespace path** is resolved from its
//! qualifier down ([`Navigation::qualified_namespace`]): the head names an
//! in-file namespace/enum declaration, every segment before the last is that
//! container's own child of a container kind, and the last segment is the member
//! the token spells — in the occurrence's own declaration space. The fail-closed
//! shapes live in `tests/analysis/qualified_member_resolution.rs`.
//!
//! # Member occurrence scope
//!
//! `R0-MEMBER-OCCURRENCE-SCOPE` and `R0-CLASSEXPR-MEMBER-OCCURRENCE`: a class
//! member, a module-scope binding, a class expression's member and an unrelated
//! object's property are separate symbols even when one spelling names all of
//! them. The tests pin interface overloads as one symbol, the member/module
//! split, class-expression members, the certified receiver proofs, static
//! versus instance members, and the project-table policy that turns an
//! unprovable cross-file rename into a refusal instead of a partial edit.
//!
//! # How an answer is read
//!
//! Expectations quote the DevEco reference service's
//! `findRenameLocations` / `getDefinitionAtPosition` answers for the same
//! fixture. A rendered answer is never just "some ranges": `lib:run#3` names the
//! fourth whole-word `run` of that file, `OTHER[l:c..l:c]` marks an edit that
//! hits no occurrence of the name (a false edit), and `REFUSED` / `NONE` are
//! distinct answers from an empty edit set.
//!
//! # ArkUI component bodies inherit the enclosing `this`
//!
//! An ArkUI component's trailing block (`Column() { … }`) is a `BlockStatement`
//! the parser builds as a direct child of the `EtsComponentExpression` that owns
//! it, so the `this` walk read it as a **function-like body** and answered
//! `Receiver::Different` for every member read inside it. The damage was not "no
//! answer": `definition` answered nothing, `references`/`highlight` silently
//! omitted the uses, and a rename from the declaration returned an edit set with
//! a hole — the partial edit the rename rules exist to forbid
//! (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The block establishes no receiver of
//! its own: `this` inside it is the enclosing component instance's, exactly as
//! `this` in a `build()`-direct expression is.
//!
//! `analysis::brace_context::BraceContext::ComponentBody` records that fact from
//! the CST — the component node's first direct `BlockStatement` child — so the
//! walk continues outward to the struct body for any component name, at any
//! nesting depth, and for a `@Builder` invocation with a trailing block. The
//! tests pin the exact UTF-16 ranges from both ends, Column/Row/nested and
//! conditional/loop sub-blocks, arrow callbacks, `@Builder`/`@LocalBuilder`/
//! `@BuilderParam` and `@ComponentV2`, the identity the read-only consumers
//! (completion, hover, signature help) must agree with, the shapes that must
//! **not** join the set (a nested `function`, an object literal's method,
//! another struct's same-named member, damaged input), the refusal a member
//! rename answers when it cannot prove the set complete, and the identity that
//! survives an edit and a close/reopen.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::namespace::NamespaceIndex;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::symbol::Namespace;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{RenameError, prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::parse;
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";

const LIB: &str = "entry/src/main/ets/lib.ets";
const PAGE: &str = "entry/src/main/ets/pages/page.ets";

/// The document a rename from `needle#occurrence` produces, with every edit
/// applied — the strongest form of the assertion: the applied text is what the
/// editor writes, and the reference's own diagnostics are quoted on it in the
/// test comments.
fn applied_rename(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> String {
    let Some(edit) = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        new_name,
    )
    .expect("valid new name") else {
        return "<no rename>".to_string();
    };
    let mut edits: Vec<lsp_types::TextEdit> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .collect();
    edits
        .sort_by_key(|edit| std::cmp::Reverse((edit.range.start.line, edit.range.start.character)));
    let mut text = source.to_string();
    for edit in edits {
        let start = offset_at_position(source, edit.range.start);
        let end = offset_at_position(source, edit.range.end);
        text.replace_range(start..end, &edit.new_text);
    }
    text
}

/// Byte offset of an LSP position in an inline source.
fn offset_at_position(source: &str, position: lsp_types::Position) -> usize {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (index, byte) in source.bytes().enumerate() {
        if line == position.line {
            break;
        }
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    let mut utf16 = 0u32;
    for (offset, character) in source[line_start..].char_indices() {
        if utf16 == position.character {
            return line_start + offset;
        }
        utf16 += character.len_utf16() as u32;
    }
    source.len()
}

/// Ranges expressed as the occurrences they span, in source order — the
/// readable form for an occurrence-set assertion.
fn occurrences_of(source: &str, needle: &str, ranges: &[lsp_types::Range]) -> Vec<usize> {
    ranges
        .iter()
        .map(|range| {
            (0..)
                .find(|occurrence| range_of(source, needle, *occurrence) == *range)
                .unwrap_or_else(|| panic!("range {range:?} is no occurrence of {needle:?}"))
        })
        .collect()
}

// --------------------------------------------------- single-file in-memory

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "occurrence-scope".to_string(),
    })
}

fn location(source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

/// The classification the namespace index gives the token at `occurrence`.
fn namespace_of(source: &str, needle: &str, occurrence: usize) -> Namespace {
    let parsed = parse(source);
    let index = NamespaceIndex::build(&parsed.green);
    index.namespace_at(TextPosition::from(
        offset_of(source, needle, occurrence) as u32
    ))
}

fn definition_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, URI, position_of(source, needle, occurrence))
}

fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        references(snapshot, URI, position_of(source, needle, occurrence), true)
            .into_iter()
            .map(|found| found.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The ranges a rename from the caret on `needle` rewrites, ascending; empty
/// when the caret names no renamable symbol.
fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let Some(edit) = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name") else {
        return Vec::new();
    };
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| edit.range)
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

// --------------------------------------------- multi-file on-disk fixtures

/// A hermetic temporary project: one `entry` module whose source root is
/// `entry/src/main/ets`, real files on disk, an [`AnalysisHost`] over it.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "occurrence-scope".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.temp.path().join(rel)
    }

    /// Write `rel` to disk and open it as a document.
    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` to disk without opening it: a *closed* file.
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// The production preload: enumerate the source root and read the import
    /// closure, so the file table is complete.
    fn preload(&mut self) {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture preload must publish a complete table: {:?}",
            self.host.input_completeness()
        );
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// One file of a fixture: URI, display label, text.
struct File<'a> {
    uri: &'a str,
    label: &'a str,
    text: &'a str,
}

/// Every whole-word occurrence of `needle`, as byte offsets.
fn whole_word_offsets(source: &str, needle: &str) -> Vec<usize> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = source.as_bytes();
    let mut offsets = Vec::new();
    let mut from = 0;
    while let Some(at) = source[from..].find(needle) {
        let start = from + at;
        let end = start + needle.len();
        let left = start == 0 || !word(bytes[start - 1]);
        let right = end == bytes.len() || !word(bytes[end]);
        if left && right {
            offsets.push(start);
        }
        from = start + 1;
    }
    offsets
}

/// Range covering `[offset, offset + len)` in `source`.
fn word_range(source: &str, offset: usize, len: usize) -> lsp_types::Range {
    lsp_types::Range {
        start: position_at(source, offset),
        end: position_at(source, offset + len),
    }
}

/// Render one edit range as the labelled occurrence it rewrites, or as an
/// `OTHER[...]` range so a *false* edit is distinguishable from a miss.
fn describe(label: &str, source: &str, range: lsp_types::Range, needles: &[&str]) -> String {
    for needle in needles {
        for (occurrence, offset) in whole_word_offsets(source, needle).into_iter().enumerate() {
            if word_range(source, offset, needle.len()) == range {
                return format!("{label}:{needle}#{occurrence}");
            }
        }
    }
    format!(
        "{label}:OTHER[{}:{}..{}:{}]",
        range.start.line, range.start.character, range.end.line, range.end.character
    )
}

/// The rename at `caret` rendered against `files`, sorted.
///
/// A refusal and a non-answer are rendered too, so no test can pass by
/// treating one of them as an empty edit set.
fn rendered_rename(
    snapshot: &AnalysisSnapshot,
    files: &[File<'_>],
    caret: &str,
    position: lsp_types::Position,
    needles: &[&str],
) -> Vec<String> {
    match rename(snapshot, caret, position, "renamed") {
        Ok(Some(edit)) => {
            let mut rendered = Vec::new();
            for (uri, edits) in edit.changes.expect("changes are keyed per document") {
                let uri = uri.as_str().to_string();
                let Some(file) = files.iter().find(|file| file.uri == uri) else {
                    rendered.push(format!("FOREIGN[{uri}]"));
                    continue;
                };
                for edit in edits {
                    rendered.push(describe(file.label, file.text, edit.range, needles));
                }
            }
            rendered.sort();
            rendered
        }
        Ok(None) => vec!["NONE".to_string()],
        Err(RenameError::Invalid(error)) => vec![format!("INVALID({})", error.0)],
        Err(RenameError::IncompleteProject(error)) => vec![format!("REFUSED({})", error.0)],
    }
}

/// The exact `(uri, range)` pairs a rename answers, sorted.
fn rename_pairs(
    snapshot: &AnalysisSnapshot,
    caret: &str,
    position: lsp_types::Position,
) -> Vec<(String, lsp_types::Range)> {
    match rename(snapshot, caret, position, "renamed") {
        Ok(Some(edit)) => {
            let mut pairs: Vec<(String, lsp_types::Range)> = edit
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
                .collect();
            pairs.sort_by(|left, right| {
                left.0
                    .cmp(&right.0)
                    .then(left.1.start.line.cmp(&right.1.start.line))
                    .then(left.1.start.character.cmp(&right.1.start.character))
            });
            pairs
        }
        _ => Vec::new(),
    }
}

/// Whether the answer is the layer's own refusal to answer (never an edit).
fn is_refusal(answer: &[String]) -> bool {
    answer.len() == 1 && answer[0].starts_with("REFUSED(")
}

// ---------------------------------------------------------------- fixtures

/// Two interface member signatures under one name, plus a **same-named
/// non-target**: the module-level `const pick` (and its read) is a value of the
/// same spelling, so a collector that matched by name alone would add it; the
/// interface member's symbol must not.
const F3_OVERLOADS: &str = concat!(
    "interface I {\n",
    "  pick(a: number): void;\n",
    "  pick(a: string): void;\n",
    "}\n",
    "const pick = 1;\n",
    "export const kept = pick;\n",
);

/// The overload pair with call sites: a declared value of the interface type.
const F3_WITH_USES: &str = concat!(
    "interface I {\n",
    "  pick(a: number): void;\n",
    "  pick(a: string): void;\n",
    "}\n",
    "declare const i: I;\n",
    "i.pick(1);\n",
    "i.pick('a');\n",
);

/// A module-scope declaration sharing its name with a member.
const F4_MODULE_AND_MEMBER: &str = concat!(
    "const run = 1;\n",
    "export class Box {\n",
    "  run() {}\n",
    "  go() { return this.run(); }\n",
    "}\n",
    "export const u = run;\n",
);

/// Two unrelated classes with the same member name.
const F4_TWO_CLASSES: &str = concat!(
    "class A { run() {} }\n",
    "class B { run() {} }\n",
    "const x = new A().run();\n",
    "const y = new B().run();\n",
);

/// A top-level function, a member and an object key sharing one spelling.
const F4_FUNCTION_MEMBER_KEY: &str = concat!(
    "function pick() {}\n",
    "class A { pick() {} }\n",
    "const o = { pick: 1 };\n",
    "const v = o.pick;\n",
    "const w = new A().pick;\n",
);

/// A class expression's own member and use.
const CE_OWN_MEMBER: &str = concat!(
    "const C = class { m() { return 1; } };\n",
    "const c = new C();\n",
    "c.m();\n",
);

/// A class expression member colliding with an outer binding.
const CE_OUTER_COLLISION: &str = concat!(
    "function m() {}\n",
    "const C = class { m() { return m; } };\n",
);

/// The class *declaration* control for the shape above.
const DECL_OUTER_COLLISION: &str = concat!("function m() {}\n", "class C { m() { return m; } }\n",);

/// Every receiver-proof spelling the layer certifies, in one file.
const RECEIVER_PROOFS: &str = concat!(
    "class Box {\n",
    "  run() {}\n",
    "  go() { return this.run(); }\n",
    "  make() { return { f: () => this.run() }; }\n",
    "  static srun() {}\n",
    "}\n",
    "const b = new Box();\n",
    "const c = b.run();\n",
    "const d = new Box().run();\n",
    "const e = Box.srun;\n",
    "const { run } = b;\n",
    "const { run: local } = b;\n",
    "const s = b['run'];\n",
    "function takes(box: Box) { return box.run(); }\n",
);

/// An exported class body and a closed importer that uses its member.
const EXPORTED_CLASS_LIB: &str = concat!("export class Box {\n", "  run() {}\n", "}\n");
const EXPORTED_CLASS_PAGE: &str = concat!(
    "import { Box } from '../lib';\n",
    "export const u = new Box().run();\n",
);

/// The interface counterpart of the pair above.
const INTERFACE_LIB: &str = concat!("export interface I {\n", "  run(): void;\n", "}\n");
const INTERFACE_PAGE: &str = concat!(
    "import { I } from '../lib';\n",
    "export function f(i: I) { return i.run(); }\n",
);

// ---------------------------------------------------------------------------
// Generic class headers: the anonymous header's type-parameter list
// ---------------------------------------------------------------------------

/// The corrupting shape: an anonymous generic class expression under a
/// same-named const.
///
/// Its parameter list is type syntax, so no value rename can reach the
/// parameter declaration, and the parameter's uses stay type occurrences. The
/// reference answers the const's own set `{T#0}` and the parameter's set
/// `{T#1 (decl), T#2 (heritage type argument), T#3 (field type annotation)}`,
/// in both rename directions.
#[test]
fn an_anonymous_generic_header_keeps_its_type_parameters() {
    let source = concat!(
        "const T = 1;\n",
        "const C = class<T> extends Box<T> { v!: T };\n",
    );
    let snapshot = snapshot_for(project(), URI, source);

    // The declaration name is `None`, so `<T>` opens the type-parameter span:
    // the parameter declaration and both uses are type occurrences, and the
    // const stays the only value occurrence of the name.
    assert_eq!(namespace_of(source, "T", 0), Namespace::Value);
    for occurrence in [1, 2, 3] {
        assert_eq!(
            namespace_of(source, "T", occurrence),
            Namespace::Type,
            "the parameter declaration and its uses are type syntax"
        );
    }

    // Renaming the const rewrites the const and nothing else. A rename that
    // also rewrote `T#1` would produce
    // `class<renamed> extends Box<T> { v!: T }` — two TS 2304 errors the
    // reference's own rename does not produce.
    assert_eq!(
        occurrences_of(source, "T", &rename_ranges(&snapshot, source, "T", 0)),
        vec![0],
        "renaming the const must not rewrite the parameter declaration"
    );
    assert_eq!(
        occurrences_of(source, "T", &reference_ranges(&snapshot, source, "T", 0)),
        vec![0]
    );
    assert_eq!(
        definition_at(&snapshot, source, "T", 0),
        Some(location(source, "T", 0))
    );

    // The parameter is not *bound* (see the residual pin below), so its own
    // tokens answer nothing rather than a wrong symbol.
    for occurrence in [1, 2, 3] {
        assert_eq!(
            definition_at(&snapshot, source, "T", occurrence),
            None,
            "the reference binds the parameter here; this crate answers nothing"
        );
        assert!(reference_ranges(&snapshot, source, "T", occurrence).is_empty());
        assert!(rename_ranges(&snapshot, source, "T", occurrence).is_empty());
    }
}

/// The same header without a heritage clause, with the const declared *after*
/// the expression: neither direction may merge. The reference answers the
/// const's set `{T#2}` and the parameter's set `{T#0 (decl), T#1 (field
/// type)}`.
#[test]
fn the_parameter_declaration_never_joins_a_value_occurrence_set_in_either_order() {
    let source = concat!("const C = class<T> { v!: T };\n", "const T = 1;\n");
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(namespace_of(source, "T", 0), Namespace::Type);
    assert_eq!(namespace_of(source, "T", 1), Namespace::Type);
    assert_eq!(namespace_of(source, "T", 2), Namespace::Value);
    // Renaming the const (the later declaration) rewrites only itself…
    assert_eq!(
        occurrences_of(source, "T", &rename_ranges(&snapshot, source, "T", 2)),
        vec![2]
    );
    assert_eq!(
        occurrences_of(source, "T", &reference_ranges(&snapshot, source, "T", 2)),
        vec![2]
    );
    // …and the parameter declaration is not a renamable value at all.
    assert!(rename_ranges(&snapshot, source, "T", 0).is_empty());
    assert_eq!(
        definition_at(&snapshot, source, "T", 0),
        None,
        "the parameter declaration names no symbol; a bare-name fall-through answers the same-named const"
    );
}

/// A *named* generic class expression and the named declaration shapes keep
/// their reading: the name search still finds the declaration name, and the
/// type-parameter list after it.
#[test]
fn named_generic_headers_are_unchanged() {
    let source = concat!(
        "class Base {}\n",
        "interface Iface { x: number; }\n",
        "class Box<T> extends Base implements Iface { v!: T; }\n",
        "const C = class Named<T> extends Base { v!: T };\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // `class Box<T>` (T#0 declaration, T#1 field) and `class Named<T>`
    // (T#2, T#3): every `T` is type syntax in both named headers.
    for occurrence in 0..4 {
        assert_eq!(namespace_of(source, "T", occurrence), Namespace::Type);
    }
    assert_eq!(namespace_of(source, "Base", 0), Namespace::Value);
    assert_eq!(namespace_of(source, "Base", 1), Namespace::Value);
    assert_eq!(namespace_of(source, "Base", 2), Namespace::Value);
    assert_eq!(namespace_of(source, "Iface", 0), Namespace::Type);
    assert_eq!(namespace_of(source, "Iface", 1), Namespace::Type);
    assert_eq!(namespace_of(source, "v", 0), Namespace::Value);
    // The heritage callees still resolve to their declarations, in both the
    // declaration and the named-expression header (reference: the same three
    // and the same two locations).
    assert_eq!(
        occurrences_of(source, "Base", &rename_ranges(&snapshot, source, "Base", 0)),
        vec![0, 1, 2],
        "the module class and both heritage callees"
    );
    assert_eq!(
        occurrences_of(
            source,
            "Iface",
            &rename_ranges(&snapshot, source, "Iface", 0)
        ),
        vec![0, 1],
        "the interface and the implements clause"
    );
}

/// Every header shape keeps its reading: the anonymous both-clause header, the
/// clause-less `implements` header, the `struct` header, and the
/// parenthesised heritage expression.
#[test]
fn the_earlier_heritage_fix_is_intact() {
    let source = concat!(
        "class Base { b() {} }\n",
        "interface Iface { x: number; }\n",
        "const C = class extends Base implements Iface { m() {} };\n",
        "const D = class implements Iface {};\n",
        "struct S extends Base {}\n",
        "const E = class<T> extends mixin(Base)<T> {};\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(namespace_of(source, "Base", 1), Namespace::Value);
    assert_eq!(namespace_of(source, "Iface", 1), Namespace::Type);
    assert_eq!(namespace_of(source, "Iface", 2), Namespace::Type);
    assert_eq!(namespace_of(source, "Base", 2), Namespace::Value, "struct");
    assert_eq!(namespace_of(source, "mixin", 0), Namespace::Value);
    assert_eq!(namespace_of(source, "Base", 3), Namespace::Value);
    assert_eq!(namespace_of(source, "T", 0), Namespace::Type);
    assert_eq!(namespace_of(source, "T", 1), Namespace::Type);
    assert_eq!(
        occurrences_of(
            source,
            "Iface",
            &rename_ranges(&snapshot, source, "Iface", 0)
        ),
        vec![0, 1, 2],
        "the interface, the both-clause header and the implements-only header"
    );
    assert_eq!(
        occurrences_of(source, "Base", &rename_ranges(&snapshot, source, "Base", 0)),
        vec![0, 1, 2, 3],
        "the class, its two heritage callees and the expression callee"
    );
}

/// The clause-less `const D = class implements {};` residual stays as it is:
/// the parser records the anonymous expression as a class named `implements`,
/// whose name token is not navigable.
#[test]
fn the_clause_less_implements_residual_is_unchanged() {
    let source = "const D = class implements {};\n";
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(namespace_of(source, "implements", 0), Namespace::Value);
    assert_eq!(definition_at(&snapshot, source, "implements", 0), None);
}

// ---------------------------------------------------------------------------
// Generic class headers: the binding residual
// ---------------------------------------------------------------------------

/// **Residual: class, interface and type-alias type parameters bind nothing.**
/// Their declarations and uses are classified correctly, but a rename at the
/// parameter declaration or at one of its uses answers nothing.
///
/// The reference answers: `class Box<T> { v!: T }` — the parameter's set is
/// `{0:10-0:11 (decl), 0:19-0:20 (use)}`; `interface I<T> { v: T }` —
/// `{0:12-0:13, 0:20-0:21}`; `type A<T> = T[]` — `{0:7-0:8, 0:12-0:13}`. The
/// same-named const stays a separate symbol in every case (that separation is
/// what the value-occurrence fix establishes).
///
/// Closing this needs `crates/arkts/lsp/src/syntax/parser/item.rs` to record a
/// class/interface declaration's `<T>` names on `Item::signature` (a type
/// alias's names are recorded but nothing consumes them; classes and
/// interfaces record none), plus a scope for the declaration's span in
/// `analysis/scope.rs`. Function and method type parameters are already bound
/// through the function-body signature scope — the control below.
#[test]
fn class_and_interface_type_parameters_stay_unbound() {
    for (source, parameter, use_, constant) in [
        (
            concat!("class Box<T> { v!: T }\n", "const T = 1;\n"),
            0usize,
            1usize,
            2usize,
        ),
        (
            concat!("interface I<T> { v: T }\n", "const T = 1;\n"),
            0,
            1,
            2,
        ),
        (concat!("type A<T> = T[];\n", "const T = 1;\n"), 0, 1, 2),
        (
            concat!("const T = 1;\n", "const C = class<T> { v!: T };\n"),
            1,
            2,
            0,
        ),
    ] {
        let snapshot = snapshot_for(project(), URI, source);
        assert_eq!(namespace_of(source, "T", parameter), Namespace::Type);
        assert_eq!(namespace_of(source, "T", use_), Namespace::Type);
        assert_eq!(namespace_of(source, "T", constant), Namespace::Value);
        // The value side holds for all four shapes: the value's set is the
        // value.
        assert_eq!(
            occurrences_of(
                source,
                "T",
                &rename_ranges(&snapshot, source, "T", constant)
            ),
            vec![constant],
            "{source:?}: a value rename must not rewrite the parameter"
        );
        // The parameter binds nothing in all four.
        assert!(
            rename_ranges(&snapshot, source, "T", parameter).is_empty(),
            "{source:?}: reference renames the declaration and its uses"
        );
        assert!(
            reference_ranges(&snapshot, source, "T", use_).is_empty(),
            "{source:?}: reference answers the parameter here"
        );
    }
}

/// Control: function and method type parameters *are* bound, so the two
/// parameters are not confused with a same-named value — the const stays
/// separate from the parameter, in both directions.
///
/// The reference answers the parameter's set `{decl, annotation, return type}`
/// and the const its own.
#[test]
fn function_type_parameters_are_bound_and_stay_separate_from_a_value() {
    let source = concat!(
        "function f<T>(x: T): T { return x; }\n",
        "class C { m<T>(x: T): T { return x; } }\n",
        "const T = 1;\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // `function f` 0-2, `m<T>` 3-5, the const 6.
    assert_eq!(
        occurrences_of(source, "T", &rename_ranges(&snapshot, source, "T", 0)),
        vec![0, 1, 2]
    );
    assert_eq!(
        occurrences_of(source, "T", &rename_ranges(&snapshot, source, "T", 3)),
        vec![3, 4, 5]
    );
    assert_eq!(
        occurrences_of(source, "T", &rename_ranges(&snapshot, source, "T", 6)),
        vec![6]
    );
    assert_eq!(
        definition_at(&snapshot, source, "T", 1),
        Some(location(source, "T", 0))
    );
    assert_eq!(
        definition_at(&snapshot, source, "T", 4),
        Some(location(source, "T", 3))
    );
}

// ---------------------------------------------------------------------------
// Qualified names
// ---------------------------------------------------------------------------

/// A heritage callee of a qualified name resolves through its qualifier: the
/// in-file namespace declares the callee, and the module-level class of the
/// same name is its own token.
///
/// The reference answers the module `Base`'s declaration alone
/// (`{0:6-0:10}`), the namespace member's declaration and its `ns.Base` clause
/// (`{1:28-1:32, 2:19-2:23}`), and `getDefinitionAtPosition` on the qualified
/// callee answers the namespace member.
#[test]
fn a_qualified_heritage_callee_resolves_through_its_namespace() {
    let source = concat!(
        "class Base {}\n",
        "namespace ns { export class Base {} }\n",
        "class D extends ns.Base {}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(namespace_of(source, "Base", 0), Namespace::Value);
    assert_eq!(namespace_of(source, "Base", 1), Namespace::Value);
    assert_eq!(namespace_of(source, "Base", 2), Namespace::Value);

    // The module class is its own token: the module declaration, nothing else.
    assert_eq!(
        occurrences_of(
            source,
            "Base",
            &reference_ranges(&snapshot, source, "Base", 0)
        ),
        vec![0]
    );
    assert_eq!(
        occurrences_of(source, "Base", &rename_ranges(&snapshot, source, "Base", 0)),
        vec![0]
    );
    // The namespace member is its declaration token and the qualified clause.
    for occurrence in [1, 2] {
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &reference_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![1, 2],
            "the namespace member and its clause, caret {occurrence}"
        );
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &rename_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![1, 2],
            "a rename of either spelling rewrites the same pair"
        );
    }
    assert_eq!(
        definition_at(&snapshot, source, "Base", 2),
        Some(location(source, "Base", 1)),
        "definition on the qualified callee answers the namespace member"
    );
    assert_eq!(
        applied_rename(&snapshot, source, "Base", 1, "Root"),
        concat!(
            "class Base {}\n",
            "namespace ns { export class Root {} }\n",
            "class D extends ns.Root {}\n",
        ),
        "the applied text keeps both bindings resolvable"
    );
    assert_eq!(
        applied_rename(&snapshot, source, "Base", 0, "Root"),
        concat!(
            "class Root {}\n",
            "namespace ns { export class Base {} }\n",
            "class D extends ns.Base {}\n",
        ),
        "the module class' rename never reaches the namespace clause"
    );
}

/// The same two bindings with an unqualified clause beside the qualified one:
/// each answers its own pair, and the unqualified clause belongs to the module
/// class while the qualified one belongs to the namespace member.
///
/// The reference answers module `Base` = `{0:6-0:10, 2:16-2:20}` and namespace
/// `Base` = `{1:28-1:32, 3:19-3:23}`, and `getDefinitionAtPosition` on the
/// qualified callee answers the namespace member.
#[test]
fn the_two_bindings_keep_their_own_sets_in_both_directions() {
    let source = concat!(
        "class Base {}\n",
        "namespace ns { export class Base {} }\n",
        "class C extends Base {}\n",
        "class D extends ns.Base {}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    for occurrence in [0, 2] {
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &reference_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![0, 2],
            "the module class, its declaration and `class C extends Base`"
        );
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &rename_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![0, 2]
        );
    }
    for occurrence in [1, 3] {
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &reference_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![1, 3],
            "the namespace member, its declaration and `ns.Base`"
        );
        assert_eq!(
            occurrences_of(
                source,
                "Base",
                &rename_ranges(&snapshot, source, "Base", occurrence)
            ),
            vec![1, 3]
        );
    }
    assert_eq!(
        definition_at(&snapshot, source, "Base", 3),
        Some(location(source, "Base", 1)),
        "definition on the qualified callee answers the namespace member"
    );
    assert_eq!(
        applied_rename(&snapshot, source, "Base", 0, "Root"),
        concat!(
            "class Root {}\n",
            "namespace ns { export class Base {} }\n",
            "class C extends Root {}\n",
            "class D extends ns.Base {}\n",
        )
    );
    assert_eq!(
        applied_rename(&snapshot, source, "Base", 1, "Root"),
        concat!(
            "class Base {}\n",
            "namespace ns { export class Root {} }\n",
            "class C extends Base {}\n",
            "class D extends ns.Root {}\n",
        )
    );
}

/// A qualified *value* and *function* reference behave like the qualified
/// heritage callee: each member answers its own declaration and its qualified
/// read, and the module binding answers its own token alone.
///
/// The reference answers namespace `v` = `{0:28-0:29, 3:13-3:14}` and module
/// `v` = `{1:6-1:7}`, namespace `g` = `{0:51-0:52, 4:3-4:4}` and module `g` =
/// `{2:9-2:10}`; `getDefinitionAtPosition` on `ns.v` answers the namespace
/// member.
#[test]
fn qualified_values_and_functions_keep_their_own_bindings() {
    let source = concat!(
        "namespace ns { export const v = 1; export function g() {} }\n",
        "const v = 2;\n",
        "function g() {}\n",
        "const x = ns.v;\n",
        "ns.g();\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    for occurrence in [0, 2] {
        assert_eq!(
            occurrences_of(
                source,
                "v",
                &rename_ranges(&snapshot, source, "v", occurrence)
            ),
            vec![0, 2],
            "the namespace's `v`: its declaration and `ns.v`"
        );
        assert_eq!(
            occurrences_of(
                source,
                "g",
                &rename_ranges(&snapshot, source, "g", occurrence)
            ),
            vec![0, 2],
            "the namespace's `g`: its declaration and `ns.g()`"
        );
    }
    assert_eq!(
        occurrences_of(source, "v", &rename_ranges(&snapshot, source, "v", 1)),
        vec![1],
        "the module `const v` answers its declaration alone"
    );
    assert_eq!(
        occurrences_of(source, "g", &rename_ranges(&snapshot, source, "g", 1)),
        vec![1],
        "the module `function g` answers its declaration alone"
    );
    assert_eq!(
        definition_at(&snapshot, source, "v", 2),
        Some(location(source, "v", 0))
    );
    assert_eq!(
        definition_at(&snapshot, source, "v", 1),
        Some(location(source, "v", 1))
    );
    assert_eq!(
        applied_rename(&snapshot, source, "v", 0, "renamed"),
        concat!(
            "namespace ns { export const renamed = 1; export function g() {} }\n",
            "const v = 2;\n",
            "function g() {}\n",
            "const x = ns.renamed;\n",
            "ns.g();\n",
        )
    );
}

// ---------------------------------------------------------------------------
// Interface overloads
// ---------------------------------------------------------------------------

/// Two interface member signatures of one name are one symbol: a caret on
/// either signature answers both. The reference's `findRenameLocations`
/// returns the same two tokens from each caret.
#[test]
fn interface_member_overloads_are_one_symbol() {
    let mut project = Project::new();
    let uri = project.open(LIB, F3_OVERLOADS);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F3_OVERLOADS,
    }];
    let both = vec!["lib:pick#0".to_string(), "lib:pick#1".to_string()];
    for occurrence in 0..2 {
        let answer = rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(F3_OVERLOADS, "pick", occurrence),
            &["pick"],
        );
        assert_eq!(
            answer, both,
            "caret on signature #{occurrence}: both signatures are one overload group"
        );
        // The fixture's `const pick` (token ) and its read are a
        // different symbol. Without them in the fixture the exact set above
        // could not distinguish a scope-aware collector from a name-only one.
        assert!(
            !answer
                .iter()
                .any(|token| token.ends_with("#2") || token.ends_with("#3")),
            "the same-named module declaration and its read are not the interface member: \
             {answer:?}"
        );
    }
}

/// The overload group with call sites: every caret over the four `pick` tokens
/// answers all four, calls included. The reference renames both signatures and
/// both calls from any of them.
#[test]
fn interface_member_uses_join_the_overload_group() {
    let mut project = Project::new();
    let uri = project.open(LIB, F3_WITH_USES);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F3_WITH_USES,
    }];
    let all = vec![
        "lib:pick#0".to_string(),
        "lib:pick#1".to_string(),
        "lib:pick#2".to_string(),
        "lib:pick#3".to_string(),
    ];
    for occurrence in 0..4 {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(F3_WITH_USES, "pick", occurrence),
                &["pick"],
            ),
            all,
            "caret on token #{occurrence}: the reference renames both signatures and both calls"
        );
    }
}

// ---------------------------------------------------------------------------
// Module scope versus member scope
// ---------------------------------------------------------------------------

/// A module-scope const's rename covers its declaration and its module-scope
/// use, and never a same-named class member or its `this.run()`. The reference
/// answers `{run#0, run#3}` from either module-scope caret.
#[test]
fn a_module_scope_rename_leaves_a_same_named_member_alone() {
    let mut project = Project::new();
    let uri = project.open(LIB, F4_MODULE_AND_MEMBER);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F4_MODULE_AND_MEMBER,
    }];
    let module_set = vec!["lib:run#0".to_string(), "lib:run#3".to_string()];
    for occurrence in [0usize, 3] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(F4_MODULE_AND_MEMBER, "run", occurrence),
                &["run"],
            ),
            module_set,
            "caret on the module-scope token #{occurrence}"
        );
    }
}

/// The member side of the same fixture: a caret on the member's own declaration
/// or its `this.run()` use answers the member, never the module declaration.
/// The reference answers `{run#1, run#2}` from both carets.
#[test]
fn the_member_use_caret_answers_the_member_not_the_module_declaration() {
    let mut project = Project::new();
    let uri = project.open(LIB, F4_MODULE_AND_MEMBER);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F4_MODULE_AND_MEMBER,
    }];
    let member_set = vec!["lib:run#1".to_string(), "lib:run#2".to_string()];
    for occurrence in [1usize, 2] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(F4_MODULE_AND_MEMBER, "run", occurrence),
                &["run"],
            ),
            member_set,
            "caret on member token #{occurrence}"
        );
    }
}

/// The two `run` members of two unrelated classes are two symbols: `A`'s caret
/// answers `{run#0, run#2}` and `B`'s answers `{run#1, run#3}`. The reference
/// answers each pair from both of its carets.
#[test]
fn two_unrelated_classes_members_are_two_symbols() {
    let mut project = Project::new();
    let uri = project.open(LIB, F4_TWO_CLASSES);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F4_TWO_CLASSES,
    }];
    let a_set = vec!["lib:run#0".to_string(), "lib:run#2".to_string()];
    let b_set = vec!["lib:run#1".to_string(), "lib:run#3".to_string()];
    for (occurrence, expected) in [(0usize, &a_set), (2, &a_set), (1, &b_set), (3, &b_set)] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(F4_TWO_CLASSES, "run", occurrence),
                &["run"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }
}

/// `R0-OBJECT-PROPERTY-SYMBOL`: an object literal's property key and its
/// accesses are a symbol of their own (`kind=property`).
///
/// The reference sees three disjoint symbols for one spelling: the function
/// `{pick#0}`, the member `{pick#1, pick#4}`, and the object property
/// `{pick#2, pick#3}` (its key and its `o.pick` access). This layer answers all
/// three sets, each from the carets that belong to it; a same-named token of
/// another symbol never joins one.
#[test]
fn a_top_level_function_member_and_object_key_are_three_symbols() {
    let mut project = Project::new();
    let uri = project.open(LIB, F4_FUNCTION_MEMBER_KEY);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: F4_FUNCTION_MEMBER_KEY,
    }];
    let function_set = vec!["lib:pick#0".to_string()];
    let member_set = vec!["lib:pick#1".to_string(), "lib:pick#4".to_string()];
    let key_set = vec!["lib:pick#2".to_string(), "lib:pick#3".to_string()];
    for (occurrence, expected) in [
        (0usize, &function_set),
        (1, &member_set),
        (2, &key_set),
        (3, &key_set),
        (4, &member_set),
    ] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(F4_FUNCTION_MEMBER_KEY, "pick", occurrence),
                &["pick"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }
}

// ---------------------------------------------------------------------------
// Object-literal property symbols (`R0-OBJECT-PROPERTY-SYMBOL`)
// ---------------------------------------------------------------------------

/// A **shorthand** property `{ pick }` both declares the property and reads the
/// local it binds. Renaming the **property** reaches the shorthand key and every
/// access, and the key's edit keeps the local it binds (`renamed: pick`), so the
/// shorthand keeps pointing at the same local. The local's own occurrences are
/// never in the property's set.
#[test]
fn a_shorthand_property_keeps_the_local_it_binds() {
    const SHORTHAND: &str = concat!(
        "const pick = 1;\n",
        "const o = { pick };\n",
        "const v = o.pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHORTHAND);
    for caret in [1, 2] {
        assert_eq!(
            occurrences_of(
                SHORTHAND,
                "pick",
                &rename_ranges(&snapshot, SHORTHAND, "pick", caret)
            ),
            vec![1, 2],
            "the property caret #{caret} answers the shorthand key and the access"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, SHORTHAND, "pick", 1, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = { renamed: pick };\n",
            "const v = o.renamed;\n",
        ),
        "the shorthand keeps its local beside the new property name"
    );
}

/// A **computed key** (`{ [key]: 1 }`) names no property this layer can fold:
/// its name is an expression. An access the literal cannot be proven to declare
/// (`o.a` beside `{ [key]: 1 }`) therefore fails closed — `rename` answers
/// `null`, never a same-named binding — while the computed expression itself is
/// an ordinary value use of its local.
#[test]
fn a_computed_property_key_fails_closed_and_keeps_its_expression_a_value_use() {
    const COMPUTED: &str = concat!(
        "const key = 'a';\n",
        "const o = { [key]: 1 };\n",
        "const v = o.a;\n",
        "const w = key;\n",
    );
    let snapshot = snapshot_for(project(), URI, COMPUTED);
    // The access into a literal that declares no static `a` names nothing.
    assert_eq!(
        rename(&snapshot, URI, position_of(COMPUTED, "a", 0), "renamed"),
        Ok(None),
        "a computed property name is not foldable, so the access fails closed"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(COMPUTED, "a", 0)),
        None
    );
    // The computed expression's own token is the local, reached normally.
    assert_eq!(
        occurrences_of(
            COMPUTED,
            "key",
            &rename_ranges(&snapshot, COMPUTED, "key", 0)
        ),
        vec![0, 1, 2],
        "the computed expression is a plain use of the local"
    );
}

/// A **destructuring** key reads the literal's property: `const { pick } = o`
/// and `const { pick: local } = o` are occurrences of the property, the
/// shorthand keeps its local, and the non-shorthand key rewrites alone.
#[test]
fn a_destructured_key_reads_the_literals_property() {
    const DESTRUCTURED: &str = concat!(
        "const o = { pick: 1 };\n",
        "const { pick: local } = o;\n",
        "const { pick } = o;\n",
    );
    let snapshot = snapshot_for(project(), URI, DESTRUCTURED);
    // Occurrences: the key, the non-shorthand pattern key, the
    // shorthand pattern key.
    for caret in [0, 1, 2] {
        assert_eq!(
            occurrences_of(
                DESTRUCTURED,
                "pick",
                &rename_ranges(&snapshot, DESTRUCTURED, "pick", caret)
            ),
            vec![0, 1, 2],
            "the property caret #{caret} answers every key that reads it"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, DESTRUCTURED, "pick", 0, "renamed"),
        concat!(
            "const o = { renamed: 1 };\n",
            "const { renamed: local } = o;\n",
            "const { renamed: pick } = o;\n",
        ),
        "the non-shorthand key rewrites alone, the shorthand keeps its local"
    );
}

/// The **local** direction of a shorthand object property: `const o = { pick }`
/// reads the local `pick`, so renaming the local keeps the property key and
/// rewrites only the value — `{ pick: renamed }`. Rewriting the single token
/// would produce `{ renamed }`, which renames the property and changes the
/// object's shape.
///
/// The property direction is the opposite edit over the same token: the key
/// caret and the `o.pick` caret write `{ renamed: pick }` and leave the local.
#[test]
fn a_shorthand_local_rename_expands_the_property() {
    const SHORTHAND: &str = concat!(
        "const pick = 1;\n",
        "const o = { pick };\n",
        "const v = o.pick;\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHORTHAND);
    // Occurrences: the local, the shorthand value, the access, the
    // local's read. The local's set is its declaration, the shorthand value and
    // the read — never the access, which reads the property.
    for caret in [0, 3] {
        assert_eq!(
            occurrences_of(
                SHORTHAND,
                "pick",
                &rename_ranges(&snapshot, SHORTHAND, "pick", caret)
            ),
            vec![0, 1, 3],
            "the local caret #{caret} owns the declaration, the shorthand value and the read"
        );
        assert_eq!(
            applied_rename(&snapshot, SHORTHAND, "pick", caret, "renamed"),
            concat!(
                "const renamed = 1;\n",
                "const o = { pick: renamed };\n",
                "const v = o.pick;\n",
                "const b = renamed;\n",
            ),
            "the local caret #{caret} expands the shorthand, keeping the key"
        );
    }
    // The property direction over the same token is unchanged: the key takes
    // the new name and the local it binds stays.
    for caret in [1, 2] {
        assert_eq!(
            occurrences_of(
                SHORTHAND,
                "pick",
                &rename_ranges(&snapshot, SHORTHAND, "pick", caret)
            ),
            vec![1, 2],
            "the property caret #{caret} owns the shorthand key and the access"
        );
        assert_eq!(
            applied_rename(&snapshot, SHORTHAND, "pick", caret, "renamed"),
            concat!(
                "const pick = 1;\n",
                "const o = { renamed: pick };\n",
                "const v = o.renamed;\n",
                "const b = pick;\n",
            ),
            "the property caret #{caret} keeps the local and renames the key"
        );
    }
}

/// The explicit anti-shape: renaming the local of a shorthand property must
/// **never** answer the single-token edit, whose applied text is `{ renamed }`
/// — a key change, and a change of the object's outward shape. Every
/// local-direction caret is read on the applied text, so a wrong edit cannot
/// hide behind a correct range.
#[test]
fn a_shorthand_local_rename_never_changes_the_key() {
    const SHORTHAND: &str = concat!(
        "const pick = 1;\n",
        "const o = { pick };\n",
        "const v = o.pick;\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHORTHAND);
    for caret in [0, 3] {
        let applied = applied_rename(&snapshot, SHORTHAND, "pick", caret, "renamed");
        assert!(
            applied.contains("{ pick: renamed }"),
            "the local caret #{caret} keeps the key and renames the value: {applied}"
        );
        assert!(
            !applied.contains("{ renamed }"),
            "the local caret #{caret} never changes the property key: {applied}"
        );
    }
}

/// The boundary of the shape reader: a **block** whose sole statement reads the
/// local (`function f() { pick }`, `() => { pick }`) is no object literal, so
/// the local rename writes the plain `renamed`. Expanding it to `pick: renamed`
/// would turn the statement into a label and change what the code does — the
/// reader must decide the value position, not merely the `{ … }` token shape.
#[test]
fn a_block_that_reads_the_local_is_no_shorthand() {
    const BLOCKS: &str = concat!(
        "const pick = 1;\n",
        "function f() { pick }\n",
        "const g = () => { pick };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, BLOCKS);
    assert_eq!(
        applied_rename(&snapshot, BLOCKS, "pick", 0, "renamed"),
        concat!(
            "const renamed = 1;\n",
            "function f() { renamed }\n",
            "const g = () => { renamed };\n",
            "const b = renamed;\n",
        ),
        "a block's read is renamed alone, never expanded into a label"
    );
}

/// The local direction of a pattern whose **source this layer cannot read**
/// (`const { pick } = o` with `o` a parameter): no property can be proven, so
/// the pattern key is the local's own declaration and the caret anchors the
/// local. The rename still keeps the key (`{ pick: renamed }`) — the safe
/// direction, never the raw `{ renamed }` that would change the property.
#[test]
fn an_unreadable_pattern_source_keeps_the_local_direction() {
    const UNREADABLE: &str = concat!(
        "function f(o: unknown) {\n",
        "  const { pick } = o;\n",
        "  return pick;\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, UNREADABLE);
    assert_eq!(
        applied_rename(&snapshot, UNREADABLE, "pick", 0, "renamed"),
        concat!(
            "function f(o: unknown) {\n",
            "  const { pick: renamed } = o;\n",
            "  return renamed;\n",
            "}\n",
        ),
        "a pattern with no readable source still expands the local, keeping the key"
    );
}

/// A **destructuring** binding is the opposite side of the same shorthand:
/// `const { pick } = o` reads the property `pick` and *binds* the local `pick`.
/// Renaming the property writes `{ renamed: pick }` (key changed, local kept);
/// renaming the local writes `{ pick: renamed }` (key kept, binding changed).
/// The two directions are pinned separately because the same token carries
/// both, and neither may collapse to `{ renamed }`.
#[test]
fn a_destructured_shorthand_local_rename_keeps_the_property_key() {
    const DESTRUCTURED: &str = concat!(
        "const o = { pick: 1 };\n",
        "const { pick } = o;\n",
        "const w = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, DESTRUCTURED);
    // Occurrences: the literal key, the pattern key, the local's read.
    // The property cares about every key that reads it, in the literal and in
    // the pattern alike.
    for caret in [0, 1] {
        assert_eq!(
            applied_rename(&snapshot, DESTRUCTURED, "pick", caret, "renamed"),
            concat!(
                "const o = { renamed: 1 };\n",
                "const { renamed: pick } = o;\n",
                "const w = pick;\n",
            ),
            "the property caret #{caret} rewrites every key that reads it"
        );
    }
    let local = applied_rename(&snapshot, DESTRUCTURED, "pick", 2, "renamed");
    assert_eq!(
        local,
        concat!(
            "const o = { pick: 1 };\n",
            "const { pick: renamed } = o;\n",
            "const w = renamed;\n",
        ),
        "the local's read changes the binding and keeps the pattern's key"
    );
    assert!(
        !local.contains("{ renamed }") && !local.contains("{ renamed:"),
        "the local direction never changes the pattern's key: {local}"
    );
}

/// **Same-name shadowing** through a shorthand: an inner local and its own
/// shorthand literal are one symbol, and the outer local with its shorthand is
/// another. Each local rename expands only its own shorthand, and neither drags
/// the other's key or read along.
#[test]
fn a_shadowed_shorthand_local_renames_its_own_literal_alone() {
    const SHADOWED: &str = concat!(
        "const pick = 1;\n",
        "const o = { pick };\n",
        "{\n",
        "  const pick = 2;\n",
        "  const inner = { pick };\n",
        "  const c = pick;\n",
        "}\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHADOWED);
    // Occurrences: the outer local, the outer shorthand, the inner
    // local, the inner shorthand, the inner read, the outer read.
    assert_eq!(
        applied_rename(&snapshot, SHADOWED, "pick", 2, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = { pick };\n",
            "{\n",
            "  const renamed = 2;\n",
            "  const inner = { pick: renamed };\n",
            "  const c = renamed;\n",
            "}\n",
            "const b = pick;\n",
        ),
        "the inner local expands its own shorthand alone"
    );
    assert_eq!(
        applied_rename(&snapshot, SHADOWED, "pick", 0, "renamed"),
        concat!(
            "const renamed = 1;\n",
            "const o = { pick: renamed };\n",
            "{\n",
            "  const pick = 2;\n",
            "  const inner = { pick };\n",
            "  const c = pick;\n",
            "}\n",
            "const b = renamed;\n",
        ),
        "the outer local expands its own shorthand alone"
    );
}

/// A shorthand property keeps its key at **every nesting depth** and whether
/// the literal is exported: the key belongs to the object's own shape, not to
/// the local binding the rename starts from.
#[test]
fn a_nested_or_exported_shorthand_keeps_its_key() {
    const NESTED: &str = concat!(
        "const pick = 1;\n",
        "const o = { inner: { pick } };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, NESTED);
    assert_eq!(
        applied_rename(&snapshot, NESTED, "pick", 0, "renamed"),
        concat!(
            "const renamed = 1;\n",
            "const o = { inner: { pick: renamed } };\n",
            "const b = renamed;\n",
        ),
        "a nested literal's shorthand keeps its key"
    );
    const EXPORTED: &str = concat!(
        "const pick = 1;\n",
        "export const o = { pick };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, EXPORTED);
    assert_eq!(
        applied_rename(&snapshot, EXPORTED, "pick", 0, "renamed"),
        concat!(
            "const renamed = 1;\n",
            "export const o = { pick: renamed };\n",
            "const b = renamed;\n",
        ),
        "an exported literal's shorthand keeps its key"
    );
}

/// A **destructuring assignment target** is the other side of the same
/// shorthand token: `({ box } = o)` assigns to a local that already exists, so
/// the caret on the token names that **local** and the edit keeps the key
/// beside it — `({ box: renamed } = o)`. Reading the token as a value object
/// literal's own property key renamed the key instead
/// (`({ renamed: box } = o)`) and left the local behind: the opposite
/// direction, and a silent one whenever the right-hand side is `any`.
///
/// The DevEco 26.0.0.851 reference answers the same shape with
/// `canRename: true` and two locations — the declaration, and the target token
/// with `prefixText: "box: "` — on both `o: any` and `o: { box?: number }`,
/// and on `o: any` it reports no diagnostic at all, so the wrong direction was
/// the only signal a user ever got.
#[test]
fn an_assignment_pattern_shorthand_renames_the_local_and_keeps_the_key() {
    const ASSIGNED: &str = concat!(
        "declare const o: any;\n",
        "let box = 0;\n",
        "({ box } = o);\n",
        "const w = box;\n",
    );
    let snapshot = snapshot_for(project(), URI, ASSIGNED);
    // Occurrences: the local, the assignment target, the read. The
    // target is the local's own token, so every caret owns the same three.
    for caret in [0, 1, 2] {
        assert_eq!(
            occurrences_of(
                ASSIGNED,
                "box",
                &rename_ranges(&snapshot, ASSIGNED, "box", caret)
            ),
            vec![0, 1, 2],
            "the local caret #{caret} owns the declaration, the target and the read"
        );
        assert_eq!(
            applied_rename(&snapshot, ASSIGNED, "box", caret, "renamed"),
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "({ box: renamed } = o);\n",
                "const w = renamed;\n",
            ),
            "the local caret #{caret} renames the target and keeps its key"
        );
        assert!(
            prepare_rename(&snapshot, URI, position_of(ASSIGNED, "box", caret)).is_some(),
            "the local caret #{caret} is advertised"
        );
    }
    // The explicit anti-shape: the target is never rewritten into a property
    // assignment, whose applied text reads `renamed: box` — a key change that
    // leaves the local's own name in the object.
    let target = applied_rename(&snapshot, ASSIGNED, "box", 1, "renamed");
    assert!(
        !target.contains("({ renamed: box }"),
        "the assignment target never changes the property key: {target}"
    );
}

/// The same target under a **concrete** right-hand side. The typed shape is the
/// one the reference reports `TS2322` on after the *wrong* edit, and the one
/// this layer used to answer with the property direction just the same; the
/// local's own set is lexically the same three tokens, and the type member the
/// annotation declares is a symbol of its own.
#[test]
fn a_typed_assignment_pattern_shorthand_renames_the_local_too() {
    const TYPED: &str = concat!(
        "declare const o: { box?: number };\n",
        "let box = 0;\n",
        "({ box } = o);\n",
        "const w = box;\n",
    );
    let snapshot = snapshot_for(project(), URI, TYPED);
    // Occurrences: the annotation's member, the local, the target,
    //  the read. The member is the type's, not the local's.
    for caret in [1, 2, 3] {
        assert_eq!(
            occurrences_of(TYPED, "box", &rename_ranges(&snapshot, TYPED, "box", caret)),
            vec![1, 2, 3],
            "the local caret #{caret} owns the local, the target and the read"
        );
        assert_eq!(
            applied_rename(&snapshot, TYPED, "box", caret, "renamed"),
            concat!(
                "declare const o: { box?: number };\n",
                "let renamed = 0;\n",
                "({ box: renamed } = o);\n",
                "const w = renamed;\n",
            ),
            "the local caret #{caret} keeps the key beside the new local"
        );
    }
}

/// The assignment pattern's **boundary shapes**: a target nested in another
/// pattern, a target carrying a default, a rest element, an iteration head, an
/// element of an array pattern and a target inside a call's parenthesis. Every
/// one of them assigns to the local, so the key is kept where the pattern has
/// one (`{ a: { m } }`, `{ m = 1 }`, `{ m }`, `[a, { m }]`) and a rest element,
/// which has no key, is rewritten alone. The reference answers the same applied
/// text for each.
#[test]
fn assignment_pattern_boundaries_keep_the_key() {
    let cases: [(&str, usize, &str); 8] = [
        (
            concat!(
                "declare const o: any;\n",
                "let box = 0;\n",
                "({ a: { box } } = o);\n",
            ),
            1,
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "({ a: { box: renamed } } = o);\n",
            ),
        ),
        (
            concat!(
                "declare const o: any;\n",
                "let box = 0;\n",
                "({ box = 1 } = o);\n",
            ),
            1,
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "({ box: renamed = 1 } = o);\n",
            ),
        ),
        (
            concat!(
                "declare const o: any;\n",
                "let box = 0;\n",
                "({ ...box } = o);\n",
            ),
            1,
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "({ ...renamed } = o);\n",
            ),
        ),
        (
            concat!(
                "declare const xs: any;\n",
                "let box = 0;\n",
                "for ({ box } of xs) {}\n",
            ),
            1,
            concat!(
                "declare const xs: any;\n",
                "let renamed = 0;\n",
                "for ({ box: renamed } of xs) {}\n",
            ),
        ),
        (
            concat!(
                "declare const o: any;\n",
                "let box = 0;\n",
                "for ({ box } in o) {}\n",
            ),
            1,
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "for ({ box: renamed } in o) {}\n",
            ),
        ),
        (
            concat!(
                "declare const xs: any;\n",
                "let box = 0;\n",
                "[box] = xs;\n",
            ),
            1,
            concat!(
                "declare const xs: any;\n",
                "let renamed = 0;\n",
                "[renamed] = xs;\n",
            ),
        ),
        (
            concat!(
                "declare const xs: any;\n",
                "let box = 0;\n",
                "let a = 0;\n",
                "[a, box] = xs;\n",
            ),
            1,
            concat!(
                "declare const xs: any;\n",
                "let renamed = 0;\n",
                "let a = 0;\n",
                "[a, renamed] = xs;\n",
            ),
        ),
        (
            concat!(
                "declare const o: any;\n",
                "let box = 0;\n",
                "f(({ box } = o));\n",
            ),
            1,
            concat!(
                "declare const o: any;\n",
                "let renamed = 0;\n",
                "f(({ box: renamed } = o));\n",
            ),
        ),
    ];
    for (source, caret, expected) in cases {
        let snapshot = snapshot_for(project(), URI, source);
        assert_eq!(
            applied_rename(&snapshot, source, "box", caret, "renamed"),
            expected,
            "the caret on the target of {source:?} keeps the key"
        );
    }
}

/// The **fail-closed** boundary: a target that names no local this file can see
/// (`declare const o: any; ({ box } = o);`). The reference falls back to the
/// shorthand's *property* on such an input — `({ renamed: box } = o)` — but
/// that is no local rename at all, and the input already fails there
/// (`TS18004`). This layer answers nothing instead: no advertised rename, no
/// occurrence set and no edit, never the single-token rewrite that would read
/// as a property change.
#[test]
fn an_assignment_target_without_a_local_refuses_the_rename() {
    const ORPHAN: &str = concat!("declare const o: any;\n", "({ box } = o);\n");
    let snapshot = snapshot_for(project(), URI, ORPHAN);
    assert!(
        prepare_rename(&snapshot, URI, position_of(ORPHAN, "box", 0)).is_none(),
        "a target with no local is not advertised"
    );
    assert!(
        rename(&snapshot, URI, position_of(ORPHAN, "box", 0), "renamed")
            .expect("valid new name")
            .is_none(),
        "a target with no local answers no edit at all"
    );
}

/// The property directions the assignment target must **not** disturb, and the
/// other half of the two-way assertion: a **non-shorthand literal key**
/// (`{ box: 1 }`) and a **keyed pattern key** (`({ box: local } = o)`) are
/// properties over a separate target, so renaming them rewrites the key alone
/// and never a same-named local — while renaming the local still rewrites
/// neither key.
#[test]
fn a_keyed_form_still_renames_the_key_and_leaves_the_local() {
    const LITERAL: &str = concat!("let box = 0;\n", "const lit = { box: 1 };\n",);
    let snapshot = snapshot_for(project(), URI, LITERAL);
    // Occurrences: the local, the literal's key.
    assert_eq!(
        applied_rename(&snapshot, LITERAL, "box", 1, "renamed"),
        concat!("let box = 0;\n", "const lit = { renamed: 1 };\n"),
        "the literal's key renames alone and leaves the same-named local"
    );
    assert_eq!(
        applied_rename(&snapshot, LITERAL, "box", 0, "renamed"),
        concat!("let renamed = 0;\n", "const lit = { box: 1 };\n"),
        "the local's rename leaves the literal's key alone"
    );
    const KEYED: &str = concat!(
        "declare const o: any;\n",
        "let local = 0;\n",
        "({ box: local } = o);\n",
    );
    let snapshot = snapshot_for(project(), URI, KEYED);
    assert_eq!(
        applied_rename(&snapshot, KEYED, "box", 0, "renamed"),
        concat!(
            "declare const o: any;\n",
            "let local = 0;\n",
            "({ renamed: local } = o);\n",
        ),
        "a keyed pattern key is a property over a separate target"
    );
}

/// **Same-name shadowing** through an assignment target: the local the target
/// assigns to and a same-named object literal's key are two symbols, so
/// renaming the local keeps the target's key and never the literal's, and
/// renaming the literal's key never touches the local's tokens.
#[test]
fn an_assignment_target_and_a_literal_key_are_separate_symbols() {
    const SHADOWED: &str = concat!(
        "let box = 0;\n",
        "const lit = { box: 1 };\n",
        "declare const o: any;\n",
        "({ box } = o);\n",
        "const w = box;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHADOWED);
    assert_eq!(
        applied_rename(&snapshot, SHADOWED, "box", 0, "renamed"),
        concat!(
            "let renamed = 0;\n",
            "const lit = { box: 1 };\n",
            "declare const o: any;\n",
            "({ box: renamed } = o);\n",
            "const w = renamed;\n",
        ),
        "the local's rename keeps the target's key and leaves the literal's"
    );
    // Occurrences: the local, the literal key, the target, the read.
    assert_eq!(
        applied_rename(&snapshot, SHADOWED, "box", 1, "renamed"),
        concat!(
            "let box = 0;\n",
            "const lit = { renamed: 1 };\n",
            "declare const o: any;\n",
            "({ box } = o);\n",
            "const w = box;\n",
        ),
        "the literal's key rename leaves the local and its target alone"
    );
}

/// A shorthand in a **value** position is no assignment target, even when it
/// sits inside one: `({ a = { box } } = o)`'s `{ box }` is the `=`-introduced
/// default **value** of `a`, and `(({ box }))` is a parenthesised literal, so
/// each caret answers exactly what the bare literal (`const lit = { box }`)
/// answers. The pattern's own target position is what the new reader reads, and
/// a value beside it keeps the literal reading the flat token run already gave
/// it — the position half is what keeps `=`-introduced groups out.
#[test]
fn a_value_literal_inside_a_pattern_is_no_assignment_target() {
    const CONTROL: &str = concat!("let box = 0;\n", "const lit = { box };\n");
    const DEFAULTED: &str = concat!(
        "let box = 0;\n",
        "declare const o: any;\n",
        "({ a = { box } } = o);\n",
    );
    const PARENTHESISED: &str = concat!("let box = 0;\n", "const v = (({ box }));\n");
    let control = snapshot_for(project(), URI, CONTROL);
    // Occurrences of every source: the local, the literal's shorthand.
    for (source, tag) in [
        (DEFAULTED, "a pattern's default value"),
        (PARENTHESISED, "a parenthesised literal"),
    ] {
        let snapshot = snapshot_for(project(), URI, source);
        for caret in [0, 1] {
            assert_eq!(
                rename_shape(&snapshot, source, caret, "box", "renamed"),
                rename_shape(&control, CONTROL, caret, "box", "renamed"),
                "caret #{caret} of {tag} answers the plain literal's own edit shape"
            );
        }
    }
}

/// **Same-name shadowing**: a module-scope `pick`, an object literal's property
/// `pick` and a class member `pick` are three symbols. Each rename rewrites its
/// own tokens alone — the local's set never takes the key or the access, and the
/// property's set never takes the local.
#[test]
fn a_property_shadowed_by_a_same_named_local_stays_its_own_symbol() {
    const SHADOWED: &str = concat!(
        "const pick = 1;\n",
        "const o = { pick: 2 };\n",
        "const a = o.pick;\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SHADOWED);
    // Occurrences: the local, the key, the access, the local's read.
    for caret in [1, 2] {
        assert_eq!(
            occurrences_of(
                SHADOWED,
                "pick",
                &rename_ranges(&snapshot, SHADOWED, "pick", caret)
            ),
            vec![1, 2],
            "the property caret #{caret} owns the key and the access"
        );
    }
    assert_eq!(
        occurrences_of(
            SHADOWED,
            "pick",
            &rename_ranges(&snapshot, SHADOWED, "pick", 0)
        ),
        vec![0, 3],
        "the local owns its declaration and its read"
    );
    assert_eq!(
        applied_rename(&snapshot, SHADOWED, "pick", 1, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = { renamed: 2 };\n",
            "const a = o.renamed;\n",
            "const b = pick;\n",
        ),
        "the property rename leaves the same-named local untouched"
    );
}

/// The **fail-closed** half of the property rename: an access whose receiver is
/// a parameter (`x.pick`) may read the property, so the property's own rename
/// refuses with the shape's message instead of answering a partial edit. The
/// refusal is the shape's, not the table's: it is the same on an incomplete
/// table and on a complete one.
#[test]
fn a_property_rename_refuses_when_an_access_cannot_be_placed() {
    const UNPROVABLE: &str = concat!(
        "const o = { pick: 1 };\n",
        "function read(x: unknown) { return x.pick; }\n",
    );
    let snapshot = snapshot_for(project(), URI, UNPROVABLE);
    let answer = rendered_rename(
        &snapshot,
        &[File {
            uri: URI,
            label: "lib",
            text: UNPROVABLE,
        }],
        URI,
        position_of(UNPROVABLE, "pick", 0),
        &["pick"],
    );
    assert!(
        is_refusal(&answer),
        "an unplaceable access refuses the property rename: {answer:?}"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(UNPROVABLE, "pick", 0)),
        None,
        "and prepareRename does not advertise it"
    );
}

/// The **closed-file** half: a literal that leaves the module as a value
/// (`export const o = { pick: 1 }`) can be read from a file the snapshot may not
/// hold, so the property rename refuses in every table state — a closed
/// importer's `o.pick` cannot be enumerated into the edit.
#[test]
fn a_property_of_an_exported_value_refuses_even_with_a_closed_importer() {
    const NS_LIB: &str = "export const o = { pick: 1 };\n";
    const NS_PAGE: &str = "import { o } from '../lib';\nexport const v = o.pick;\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB, NS_LIB);
    let page = project.write(PAGE, NS_PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: NS_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: NS_PAGE,
        },
    ];
    for (caret, source, declaring) in [(&lib_uri, NS_LIB, true), (&page_uri, NS_PAGE, false)] {
        let answer = rendered_rename(
            &snapshot,
            &files,
            caret.as_str(),
            position_of(source, "pick", 0),
            &["pick"],
        );
        if declaring {
            assert!(
                is_refusal(&answer),
                "a property of an exported value refuses at the declaring caret: {answer:?}"
            );
        } else {
            assert!(
                is_refusal(&answer) || answer == vec!["NONE".to_string()],
                "and the closed importer's own caret answers no edit either: {answer:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Class expressions and an outer binding
// ---------------------------------------------------------------------------

/// A class expression's member is its own symbol: the member caret and the
/// `c.m()` use caret both answer `{m#0, m#1}`, and the outer const answers
/// `{C#0, C#1}`, never the member. The reference returns the same both ways.
#[test]
fn a_class_expression_member_is_its_own_symbol() {
    let mut project = Project::new();
    let uri = project.open(LIB, CE_OWN_MEMBER);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: CE_OWN_MEMBER,
    }];
    let member_set = vec!["lib:m#0".to_string(), "lib:m#1".to_string()];
    for occurrence in 0..2 {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(CE_OWN_MEMBER, "m", occurrence),
                &["m"],
            ),
            member_set,
            "caret on member token #{occurrence}"
        );
    }
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(CE_OWN_MEMBER, "C", 0),
            &["C"],
        ),
        vec!["lib:C#0".to_string(), "lib:C#1".to_string()],
        "the outer const keeps its own two tokens"
    );
}

/// The class *declaration* control for the shape above: `class C { m() {} }`
/// plus `c.m()` answers `{m#0, m#1}` at both carets, which is the same answer
/// the class expression's member must give.
#[test]
fn the_class_declaration_control_answers_the_members_own_set() {
    const DECL: &str = concat!(
        "class C { m() { return 1; } }\n",
        "const c = new C();\n",
        "c.m();\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, DECL);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: DECL,
    }];
    let member_set = vec!["lib:m#0".to_string(), "lib:m#1".to_string()];
    for occurrence in 0..2 {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(DECL, "m", occurrence),
                &["m"],
            ),
            member_set,
            "caret on the declaration form's member token #{occurrence}"
        );
    }
}

/// Every caret of the **class expression** form — outer function, member, and
/// the member body's `return m` — answers the outer binding's `{m#0, m#2}`
/// when the outer name is meant, and `{m#1}` at the member. The reference
/// answers exactly those sets, and the member name is never part of the outer
/// binding's set.
#[test]
fn a_class_expression_member_never_joins_an_outer_binding() {
    let mut project = Project::new();
    let uri = project.open(LIB, CE_OUTER_COLLISION);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: CE_OUTER_COLLISION,
    }];
    let outer_set = vec!["lib:m#0".to_string(), "lib:m#2".to_string()];
    let member_set = vec!["lib:m#1".to_string()];
    for (occurrence, expected) in [(0usize, &outer_set), (1, &member_set), (2, &outer_set)] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(CE_OUTER_COLLISION, "m", occurrence),
                &["m"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }
}

/// The class **declaration** form of the same collision: the outer function's
/// caret and the `return m` caret answer the outer binding, and the member
/// caret answers `{m#1}`. The reference answers outer `{m#0, m#2}`, member
/// `{m#1}`.
#[test]
fn the_declaration_form_outer_rename_leaves_the_member_alone() {
    let mut project = Project::new();
    let uri = project.open(LIB, DECL_OUTER_COLLISION);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: DECL_OUTER_COLLISION,
    }];
    let outer_set = vec!["lib:m#0".to_string(), "lib:m#2".to_string()];
    let member_set = vec!["lib:m#1".to_string()];
    for (occurrence, expected) in [(0usize, &outer_set), (2, &outer_set), (1, &member_set)] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(DECL_OUTER_COLLISION, "m", occurrence),
                &["m"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }
}

// ---------------------------------------------------------------------------
// Exported type bodies and the project table
// ---------------------------------------------------------------------------

/// With the closed importer published by the preload, the exported member's
/// edit set covers the importer's use, for a class body and an interface body
/// alike. The reference answers the declaration and the importer's use.
#[test]
fn an_exported_members_cross_file_use_is_covered_on_a_complete_table() {
    for (lib, page) in [
        (EXPORTED_CLASS_LIB, EXPORTED_CLASS_PAGE),
        (INTERFACE_LIB, INTERFACE_PAGE),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open(LIB, lib);
        let page_path = project.write(PAGE, page);
        let page_uri = path_to_uri(&page_path);
        project.preload();
        let snapshot = project.snapshot();
        let files = [
            File {
                uri: &lib_uri,
                label: "lib",
                text: lib,
            },
            File {
                uri: &page_uri,
                label: "page",
                text: page,
            },
        ];
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &lib_uri,
                position_of(lib, "run", 0),
                &["run"],
            ),
            vec!["lib:run#0".to_string(), "page:run#0".to_string()],
            "the closed importer's use is covered on a complete table: {lib:?}"
        );
    }
}

/// An exported type body is reachable from other files, so its member's rename
/// needs the table: on an unproven table the request refuses instead of
/// answering the declaring file's token while a closed importer keeps the old
/// name. The reference answers the full set; the layer's unproven-table policy
/// answer is the refusal, for a class body and an interface body alike.
#[test]
fn an_exported_members_rename_refuses_without_the_table() {
    for (lib, page) in [
        (EXPORTED_CLASS_LIB, EXPORTED_CLASS_PAGE),
        (INTERFACE_LIB, INTERFACE_PAGE),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open(LIB, lib);
        project.write(PAGE, page);
        let snapshot = project.snapshot();
        assert!(!snapshot.project_inputs_complete());
        let files = [File {
            uri: &lib_uri,
            label: "lib",
            text: lib,
        }];
        let answer = rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(lib, "run", 0),
            &["run"],
        );
        assert!(
            is_refusal(&answer),
            "a partial edit here is the silent miss the open-importer variant refuses: \
             {answer:?} for {lib:?}"
        );
    }
}

/// The open-importer variant: the use is in the file table, so an unproven
/// table refuses with the table's message instead of editing, for a class body
/// and an interface body alike.
#[test]
fn an_open_importer_refuses_without_the_table() {
    for (lib, page) in [
        (EXPORTED_CLASS_LIB, EXPORTED_CLASS_PAGE),
        (INTERFACE_LIB, INTERFACE_PAGE),
    ] {
        let mut project = Project::new();
        let lib_uri = project.open(LIB, lib);
        project.open(PAGE, page);
        let snapshot = project.snapshot();
        assert!(!snapshot.project_inputs_complete());
        let files = [File {
            uri: &lib_uri,
            label: "lib",
            text: lib,
        }];
        let answer = rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(lib, "run", 0),
            &["run"],
        );
        assert!(
            is_refusal(&answer) && answer[0].contains("project file table is incomplete"),
            "an open importer's use is in the table, so the incomplete state refuses: {answer:?} \
             for {lib:?}"
        );
    }
}

/// A class nested in a namespace is a type body the member walker reaches: on a
/// complete table the closed importer's `new NS.Box().run()` is part of the
/// member's set. The reference answers the declaration and the importer's use.
#[test]
fn a_namespace_nested_class_member_is_enumerated_across_files() {
    const NESTED_LIB: &str = concat!(
        "export namespace NS {\n",
        "  export class Box {\n",
        "    run() {}\n",
        "  }\n",
        "}\n",
    );
    const NESTED_PAGE: &str = concat!(
        "import { NS } from '../lib';\n",
        "export const u = new NS.Box().run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, NESTED_LIB);
    let page_path = project.write(PAGE, NESTED_PAGE);
    let page_uri = path_to_uri(&page_path);
    project.preload();
    let snapshot = project.snapshot();
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: NESTED_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: NESTED_PAGE,
        },
    ];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(NESTED_LIB, "run", 0),
            &["run"],
        ),
        vec!["lib:run#0".to_string(), "page:run#0".to_string()],
    );
}

/// The in-file namespace shape the layer answers, so the cross-file case above
/// cannot be mistaken for "namespaces are unsupported". The reference answers
/// the member declaration plus `b.run()`.
#[test]
fn an_in_file_namespace_member_is_its_own_set() {
    const NESTED_IN_FILE: &str = concat!(
        "namespace ns {\n",
        "  export class Box {\n",
        "    run() {}\n",
        "  }\n",
        "}\n",
        "const b = new ns.Box();\n",
        "b.run();\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, NESTED_IN_FILE);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: NESTED_IN_FILE,
    }];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(NESTED_IN_FILE, "run", 0),
            &["run"],
        ),
        vec!["lib:run#0".to_string(), "lib:run#1".to_string()],
    );
}

/// The namespace-nested member with an **open** importer and no project table:
/// the use is in the file table, so the rename refuses with the table's message
/// instead of answering the declaring file's token.
#[test]
fn a_namespace_nested_member_refuses_without_the_table_when_the_use_is_visible() {
    const NESTED_LIB: &str = concat!(
        "export namespace NS {\n",
        "  export class Box {\n",
        "    run() {}\n",
        "  }\n",
        "}\n",
    );
    const NESTED_PAGE: &str = concat!(
        "import { NS } from '../lib';\n",
        "export const u = new NS.Box().run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, NESTED_LIB);
    let page_uri = project.open(PAGE, NESTED_PAGE);
    let snapshot = project.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: NESTED_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: NESTED_PAGE,
        },
    ];
    let answer = rendered_rename(
        &snapshot,
        &files,
        &lib_uri,
        position_of(NESTED_LIB, "run", 0),
        &["run"],
    );
    assert!(
        is_refusal(&answer) && answer[0].contains("project file table is incomplete"),
        "an open importer's use makes the nested member table-dependent: {answer:?}"
    );
}

/// The same shape with the importer **closed on disk** and no table: the
/// exported namespace publishes the body, so the rename refuses rather than
/// answering the declaring file's token while the closed importer keeps the old
/// name. The reference answers the full set; the layer's unproven-table policy
/// answer is the refusal.
#[test]
fn a_namespace_nested_member_refuses_without_the_table_when_the_importer_is_closed() {
    const NESTED_LIB: &str = concat!(
        "export namespace NS {\n",
        "  export class Box {\n",
        "    run() {}\n",
        "  }\n",
        "}\n",
    );
    const NESTED_PAGE: &str = concat!(
        "import { NS } from '../lib';\n",
        "export const u = new NS.Box().run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, NESTED_LIB);
    project.write(PAGE, NESTED_PAGE);
    let snapshot = project.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let files = [File {
        uri: &lib_uri,
        label: "lib",
        text: NESTED_LIB,
    }];
    let answer = rendered_rename(
        &snapshot,
        &files,
        &lib_uri,
        position_of(NESTED_LIB, "run", 0),
        &["run"],
    );
    assert!(
        is_refusal(&answer),
        "a partial edit here is the silent miss the open-importer variant refuses: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Cross-file receivers and static scope
// ---------------------------------------------------------------------------

/// A cross-file receiver the declaring file resolves: `const b = new Box()`
/// bound to the imported class. The reference answers the declaration and the
/// importer's `b.run()`.
#[test]
fn a_cross_file_alias_receiver_is_resolved_like_the_declaring_file() {
    const ALIAS_PAGE: &str = concat!(
        "import { Box } from '../lib';\n",
        "const b = new Box();\n",
        "export const u = b.run();\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, EXPORTED_CLASS_LIB);
    let page_path = project.write(PAGE, ALIAS_PAGE);
    let page_uri = path_to_uri(&page_path);
    project.preload();
    let snapshot = project.snapshot();
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: EXPORTED_CLASS_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: ALIAS_PAGE,
        },
    ];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(EXPORTED_CLASS_LIB, "run", 0),
            &["run"],
        ),
        vec!["lib:run#0".to_string(), "page:run#0".to_string()],
    );
}

/// A cross-file `b: Box` parameter receiver. The reference answers the
/// declaration and the importer's `b.run()`.
#[test]
fn a_cross_file_parameter_receiver_is_resolved_like_the_declaring_file() {
    const PARAM_PAGE: &str = concat!(
        "import { Box } from '../lib';\n",
        "export function f(b: Box) { return b.run(); }\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, EXPORTED_CLASS_LIB);
    let page_path = project.write(PAGE, PARAM_PAGE);
    let page_uri = path_to_uri(&page_path);
    project.preload();
    let snapshot = project.snapshot();
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: EXPORTED_CLASS_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: PARAM_PAGE,
        },
    ];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(EXPORTED_CLASS_LIB, "run", 0),
            &["run"],
        ),
        vec!["lib:run#0".to_string(), "page:run#0".to_string()],
    );
}

/// A `static` member and an instance member of the same name in one class are
/// two symbols, and each use resolves to its own.
///
/// The reference answers static `{1:9-1:12, 4:14-4:17}` (`static run` and
/// `Box.run()`) and instance `{2:2-2:5, 5:20-5:23}` (`run` and
/// `new Box().run()`); both use carets agree with their declaration. The two
/// sets are disjoint and together cover all four tokens, so a merely smaller
/// answer fails here.
#[test]
fn a_static_member_and_an_instance_member_of_one_name_are_two_symbols() {
    const STATIC_AND_INSTANCE: &str = concat!(
        "class Box {\n",
        "  static run() {}\n",
        "  run() {}\n",
        "}\n",
        "const a = Box.run();\n",
        "const b = new Box().run();\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, STATIC_AND_INSTANCE);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: STATIC_AND_INSTANCE,
    }];
    let static_set = vec!["lib:run#0".to_string(), "lib:run#2".to_string()];
    let instance_set = vec!["lib:run#1".to_string(), "lib:run#3".to_string()];
    for (occurrence, expected) in [
        (0usize, &static_set),
        (2, &static_set),
        (1, &instance_set),
        (3, &instance_set),
    ] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(STATIC_AND_INSTANCE, "run", occurrence),
                &["run"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }

    // The exact `(uri, range)` pairs, on the reference's own columns.
    let static_pairs = vec![
        (uri.clone(), range_of(STATIC_AND_INSTANCE, "run", 0)),
        (uri.clone(), range_of(STATIC_AND_INSTANCE, "run", 2)),
    ];
    let instance_pairs = vec![
        (uri.clone(), range_of(STATIC_AND_INSTANCE, "run", 1)),
        (uri.clone(), range_of(STATIC_AND_INSTANCE, "run", 3)),
    ];
    for (occurrence, expected) in [
        (0usize, &static_pairs),
        (2, &static_pairs),
        (1, &instance_pairs),
        (3, &instance_pairs),
    ] {
        assert_eq!(
            rename_pairs(
                &snapshot,
                &uri,
                position_of(STATIC_AND_INSTANCE, "run", occurrence),
            ),
            *expected,
            "caret on token #{occurrence}: the reference's exact (uri, range) pairs (static \
             {{1:9-1:12, 4:14-4:17}}, instance {{2:2-2:5, 5:20-5:23}})"
        );
    }
    // The columns really are the reference's: 1:9/4:14 static, 2:2/5:20 instance.
    assert_eq!(
        (
            static_pairs[0].1.start.line,
            static_pairs[0].1.start.character
        ),
        (1, 9)
    );
    assert_eq!(
        (
            static_pairs[1].1.start.line,
            static_pairs[1].1.start.character
        ),
        (4, 14)
    );
    assert_eq!(
        (
            instance_pairs[0].1.start.line,
            instance_pairs[0].1.start.character
        ),
        (2, 2)
    );
    assert_eq!(
        (
            instance_pairs[1].1.start.line,
            instance_pairs[1].1.start.character
        ),
        (5, 20)
    );
}

// ---------------------------------------------------------------------------
// Negative controls
// ---------------------------------------------------------------------------

/// The receiver-proof spellings, all in one file, at the member declaration
/// caret: `this.run()`, the arrow in an object literal that keeps `this`,
/// `b.run()` on `const b = new Box()`, `new Box().run()`, destructuring
/// shorthand and keyed form, the string key and `box: Box` in a parameter.
///
/// The reference answers all nine in-file member tokens, `run#0..run#8`, in
/// one set. This test keeps a scope fix honest: stopping the conflation of
/// unrelated symbols must not start dropping these.
#[test]
fn the_receiver_proof_spellings_stay_in_the_members_set() {
    let mut project = Project::new();
    let uri = project.open(LIB, RECEIVER_PROOFS);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: RECEIVER_PROOFS,
    }];
    let expected: Vec<String> = (0..9).map(|n| format!("lib:run#{n}")).collect();
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(RECEIVER_PROOFS, "run", 0),
            &["run"],
        ),
        expected,
        "every certified receiver spelling stays in the member's set"
    );
}

/// The static member beside an instance member of the same name: two symbols.
/// The reference answers `srun`'s declaration and `Box.srun`; the instance
/// member's caret never touches it.
/// A **static overload group** is one declaration group on its own side: the
/// two signature tokens and the implementation token are rewritten together,
/// while the instance member of the same name (and its call) stays out.
///
/// This is the minimal assertion for mutation `A4-member-side-merge` (issue
/// the declaration walk filters a member's extra tokens by its
/// static/instance side, and dropping that filter silently drops the overload
/// signatures from the rename set. The single-declaration test above cannot
/// see it — only a same-name group with more than one declaration token can.
#[test]
fn a_static_overload_group_keeps_its_signatures_and_the_instance_side_out() {
    const OVERLOADS: &str = concat!(
        "class Box {\n",
        "  static run(a: number): void;\n",
        "  static run(a: string): void;\n",
        "  static run(a: number | string): void {}\n",
        "  run() {}\n",
        "}\n",
        "const a = Box.run(1);\n",
        "const b = new Box().run();\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, OVERLOADS);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: OVERLOADS,
    }];
    // Tokens: run#0/ static signatures, static implementation, the
    // instance declaration, the static call, the instance call.
    let static_set = vec![
        "lib:run#0".to_string(),
        "lib:run#1".to_string(),
        "lib:run#2".to_string(),
        "lib:run#4".to_string(),
    ];
    let instance_set = vec!["lib:run#3".to_string(), "lib:run#5".to_string()];
    for (occurrence, expected) in [
        (0usize, &static_set),
        (1, &static_set),
        (2, &static_set),
        (4, &static_set),
        (3, &instance_set),
        (5, &instance_set),
    ] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(OVERLOADS, "run", occurrence),
                &["run"],
            ),
            *expected,
            "caret on token #{occurrence}"
        );
    }
}

#[test]
fn a_static_member_is_not_the_instance_member() {
    let mut project = Project::new();
    let uri = project.open(LIB, RECEIVER_PROOFS);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: RECEIVER_PROOFS,
    }];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(RECEIVER_PROOFS, "srun", 0),
            &["srun"],
        ),
        vec!["lib:srun#0".to_string(), "lib:srun#1".to_string()],
    );
}

/// A caret on the **string-key** spelling of a member (`b['run']`) resolves to
/// the member: the reference's `findRenameLocations` answers the member
/// declaration and the string token, and so does this layer.
#[test]
fn the_string_key_caret_resolves_to_the_member() {
    const STRING_KEY: &str = concat!(
        "class Box { run() {} }\n",
        "const b = new Box();\n",
        "const s = b['run'];\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, STRING_KEY);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: STRING_KEY,
    }];
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &uri,
            position_of(STRING_KEY, "run", 1),
            &["run"],
        ),
        vec!["lib:run#0".to_string(), "lib:run#1".to_string()],
    );
}

/// An unrelated object access must not be renamed without its key: the answered
/// edit has to keep the code type-checking.
///
/// Fixture (no same-named lexical binding shadows the access):
///
/// ```text
/// class Box { run() {} }
/// const other = { run: 1 };
/// export const u = new Box().run();
/// export const v = other.run;
/// ```
///
/// The reference answers the member `{run#0, run#2}` — the class declaration
/// and `new Box().run()` only; the object key and `other.run` are the
/// property's own symbol (`kind=property`). A receiver provably declared with
/// an object literal is excluded together with its key, so the member caret
/// answers that same pair and the applied text keeps `run`; a *type body*
/// receiver may be an unseen subtype, so heritage receivers keep the declaring
/// file's lexical rule and stay refused across files (the fail-closed tests
/// above).
#[test]
fn an_unshielded_unrelated_access_is_not_renamed_without_its_key() {
    const UNRELATED: &str = concat!(
        "class Box { run() {} }\n",
        "const other = { run: 1 };\n",
        "export const u = new Box().run();\n",
        "export const v = other.run;\n",
    );
    let mut project = Project::new();
    let uri = project.open(LIB, UNRELATED);
    project.preload();
    let snapshot = project.snapshot();
    let files = [File {
        uri: &uri,
        label: "lib",
        text: UNRELATED,
    }];
    let member_set = vec!["lib:run#0".to_string(), "lib:run#2".to_string()];
    for occurrence in [0usize, 2] {
        assert_eq!(
            rendered_rename(
                &snapshot,
                &files,
                &uri,
                position_of(UNRELATED, "run", occurrence),
                &["run"],
            ),
            member_set,
            "caret on the member token #{occurrence}: the reference keeps `other.run` out"
        );
    }
}

// ---------------------------------------------------------------------------
// Cross-file class-expression members
// ---------------------------------------------------------------------------

/// A class expression's member use in an **importing, open** file is part of
/// the member's symbol, and a caret on that use is a way into it.
///
/// The reference answers the same two tokens from the declaration caret and
/// from the importing file's use caret. The fixture opens the importing page,
/// because a caret request can only come from a document the client has open;
/// the closed-document variant is pinned separately below as
/// `R0-CLOSED-DOCUMENT-CARET-QUERY`.
#[test]
fn a_cross_file_class_expression_member_use_caret_resolves() {
    const CE_LIB: &str = "export const C = class { m() { return 1; } };\n";
    const CE_PAGE: &str = "import { C } from '../lib';\nexport const u = new C().m();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB, CE_LIB);
    let page_uri = project.open(PAGE, CE_PAGE);
    project.preload();
    let snapshot = project.snapshot();
    let files = [
        File {
            uri: &lib_uri,
            label: "lib",
            text: CE_LIB,
        },
        File {
            uri: &page_uri,
            label: "page",
            text: CE_PAGE,
        },
    ];

    let expected: Vec<(String, lsp_types::Range)> = vec![
        (lib_uri.clone(), range_of(CE_LIB, "m", 0)),
        (page_uri.clone(), range_of(CE_PAGE, "m", 0)),
    ];
    assert_eq!(
        rename_pairs(&snapshot, &lib_uri, position_of(CE_LIB, "m", 0)),
        expected,
        "the declaration caret covers the imported use"
    );
    assert_eq!(
        rename_pairs(&snapshot, &page_uri, position_of(CE_PAGE, "m", 0)),
        expected,
        "and the use caret answers the same symbol"
    );
    assert_eq!(
        rendered_rename(
            &snapshot,
            &files,
            &page_uri,
            position_of(CE_PAGE, "m", 0),
            &["m"],
        ),
        vec!["lib:m#0".to_string(), "page:m#0".to_string()],
    );
}

/// `R0-CLOSED-DOCUMENT-CARET-QUERY`: a caret query on a **closed** project file
/// answers the same symbol the open buffer would.
///
/// The same use with the importing file closed: the navigation anchor reads the
/// caret's text from the loaded module (the frozen input a load published) and
/// not from the open-document overlay, so a caret on a closed file resolves
/// exactly like the open one. Here the declaration caret already covers
/// `{lib:m#0, page:m#0}`; the closed page's own caret must answer the same set.
#[test]
fn a_closed_document_caret_query_resolves_the_member() {
    const CE_LIB: &str = "export const C = class { m() { return 1; } };\n";
    const CE_PAGE: &str = "import { C } from '../lib';\nexport const u = new C().m();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB, CE_LIB);
    let page = project.write(PAGE, CE_PAGE);
    let page_uri = path_to_uri(&page);
    project.preload();
    let snapshot = project.snapshot();

    // The file is in the table and the declaration caret covers its token: the
    // only thing missing is the closed file's own query position.
    assert!(snapshot.text_for_path(&page).is_some());
    assert!(!snapshot.is_open(&page_uri));
    let expected: Vec<(String, lsp_types::Range)> = vec![
        (lib_uri.clone(), range_of(CE_LIB, "m", 0)),
        (page_uri.clone(), range_of(CE_PAGE, "m", 0)),
    ];
    assert_eq!(
        rename_pairs(&snapshot, &lib_uri, position_of(CE_LIB, "m", 0)),
        expected,
        "control: the closed file's token is already in the member's set"
    );
    assert_eq!(
        rename_pairs(&snapshot, &page_uri, position_of(CE_PAGE, "m", 0)),
        expected,
        "and the closed file's own caret must answer the same symbol"
    );
}

// ---------------------------------------------------------------------------
// Imported qualifiers
// ---------------------------------------------------------------------------

/// `R0-QUALIFIED-MEMBER-CROSS-FILE-USE`: a namespace member read through an
/// imported qualifier is enumerated, so the declaring rename covers the
/// importer instead of answering a partial edit.
///
/// Fixture: `lib.ets` = `export namespace NS { export const v = 1; }`,
/// `page.ets` = `import { NS } from '../lib';\nexport const a = NS.v;`, with the
/// page **closed on disk**.
///
/// The reference answers the declaration and the importer's qualified read, and
/// the importing page's own caret answers the same pair. Here the qualifier is
/// resolved through the import — the named spelling, its alias and a
/// whole-module alias alike — so the declaring caret answers `{lib:v#0,
/// page:v#0}`; a qualifier that reaches the module without resolving the member
/// (the whole-module alias of a namespace the module nests) fails closed with a
/// refusal instead. Either way no prefix is ever answered.
#[test]
fn a_namespace_member_used_through_an_imported_qualifier_is_not_left_stale() {
    const NS_LIB: &str = "export namespace NS { export const v = 1; }\n";
    let pages = [
        "import { NS } from '../lib';\nexport const a = NS.v;\n",
        "import { NS as Alias } from '../lib';\nexport const a = Alias.v;\n",
        "import * as NS from '../lib';\nexport const a = NS.v;\n",
    ];
    for page_text in pages {
        let mut project = Project::new();
        let lib_uri = project.open(LIB, NS_LIB);
        let page_path = project.write(PAGE, page_text);
        let page_uri = path_to_uri(&page_path);
        project.preload();
        let snapshot = project.snapshot();
        let files = [
            File {
                uri: &lib_uri,
                label: "lib",
                text: NS_LIB,
            },
            File {
                uri: &page_uri,
                label: "page",
                text: page_text,
            },
        ];
        let answer = rendered_rename(
            &snapshot,
            &files,
            &lib_uri,
            position_of(NS_LIB, "v", 0),
            &["v"],
        );
        assert!(
            is_refusal(&answer) || answer == vec!["lib:v#0".to_string(), "page:v#0".to_string()],
            "the declaring caret must refuse or cover the importer, not answer a prefix: \
             {answer:?} for {page_text:?}"
        );
    }
}

// ------------------------------------------------- calls in member position

/// `R0-CALL-IN-MEMBER-POSITION`: a call's callee is a **value reference** even
/// when the token before it is a `,` or a block's `{` — the same prefix an
/// object-literal (or object-type) member name has in `{ name: … }` and
/// `{ name() {} }`.
///
/// The member-shape test accepted any `name (` (or `name <`) as a member, so
/// the callee was classified as an unnameable member and dropped from every
/// occurrence set. The call disappeared from `references`, and `definition` at
/// the callee answered nothing, at the first statement of a block — `{ pick();
/// }`, and so the first line of *any* function body — after a comma in an
/// argument list (`call(a, pick())`) and after a comma in an array literal
/// (`[a, pick()]`).
///
/// A member must now be followed by a body block or a return type annotation,
/// which a call never is; the object-literal method, the object-type method
/// signature and the generic member keep their `Unnamed` answer, so they stay
/// no reference to a same-named function.
#[test]
fn a_call_callee_in_member_position_stays_a_reference() {
    let source = concat!(
        "function pick() {}\n",
        "{ pick(); }\n",
        "function body() {\n",
        "  pick();\n",
        "}\n",
        "call(a, pick());\n",
        "const xs = [a, pick()];\n",
        "const ys = [a, pick<number>()];\n",
    );
    let snapshot = snapshot_for(project(), URI, source);

    assert_eq!(
        occurrences_of(
            source,
            "pick",
            &reference_ranges(&snapshot, source, "pick", 0)
        ),
        vec![0, 1, 2, 3, 4, 5],
        "every call the declaration owns is a use, whatever precedes the callee"
    );
    for call in 1..=5 {
        assert_eq!(
            definition_at(&snapshot, source, "pick", call),
            Some(location(source, "pick", 0)),
            "definition at the callee of call #{call} names the declaration"
        );
    }

    // The member shapes the classification exists for keep their answer: the
    // member name is bound to no lexical value, so a same-named function's
    // occurrence set is the declaration alone. The **object type**'s member
    // names nothing this layer models, while the **object literal**'s method is
    // a property symbol of its own (`R0-OBJECT-PROPERTY-SYMBOL`), so its own
    // caret names that property's key.
    let members = concat!(
        "type T = { member(): void };\n",
        "const o = { member() { return 1 } };\n",
        "const g = { run<T>(x: T) { return x } };\n",
        "type G = { run<T>(): T };\n",
        "function member() {}\n",
        "function run() {}\n",
    );
    let snapshot = snapshot_for(project(), URI, members);
    assert_eq!(
        occurrences_of(
            members,
            "member",
            &reference_ranges(&snapshot, members, "member", 2)
        ),
        vec![2],
        "an object-literal method and an object-type member bind no value"
    );
    assert_eq!(
        occurrences_of(
            members,
            "run",
            &reference_ranges(&snapshot, members, "run", 2)
        ),
        vec![2],
        "a generic member is a member, not a call of the same-named function"
    );
    assert_eq!(
        definition_at(&snapshot, members, "member", 0),
        None,
        "definition on an object type's member name stays empty"
    );
    assert_eq!(
        definition_at(&snapshot, members, "member", 1),
        Some(location(members, "member", 1)),
        "definition on the literal's method names the property it declares"
    );
}

/// A **label block** (`outer: { pick }`) is a statement, not an object
/// literal: the colon before the brace is the label's separator, so the
/// block's `pick` is the local read it spells. Every caret in the block renames
/// that read — the applied text is `{ renamed }`, never `{ pick: renamed }`,
/// which would turn the read into a label (`R0-OBJECT-PROPERTY-SYMBOL`).
#[test]
fn a_label_block_is_a_block_not_an_object_literal() {
    const LABELLED: &str = concat!(
        "const pick = 1;\n",
        "outer: { pick }\n",
        "const b = pick;\n",
    );
    const RENAMED: &str = concat!(
        "const renamed = 1;\n",
        "outer: { renamed }\n",
        "const b = renamed;\n",
    );
    let snapshot = snapshot_for(project(), URI, LABELLED);
    // Occurrences: the local, the block's read, the local's read.
    for caret in [0, 1, 2] {
        assert_eq!(
            applied_rename(&snapshot, LABELLED, "pick", caret, "renamed"),
            RENAMED,
            "the label-block caret #{caret} renames the block's contents alone"
        );
    }
    assert!(
        !applied_rename(&snapshot, LABELLED, "pick", 1, "renamed").contains("pick: renamed"),
        "a label block never writes the property shape that would become a label"
    );
}

/// A `case`/`default` clause's body brace is a statement block too, and the
/// case **expression's** own ternary colon must not change that: the CST places
/// the clause's colon, whatever the expression spells before it.
#[test]
fn a_case_or_default_block_is_a_block_not_an_object_literal() {
    const SWITCH: &str = concat!(
        "const pick = 1;\n",
        "function f(x: number) {\n",
        "  switch (x) {\n",
        "    case 1: { pick }\n",
        "    default: { pick }\n",
        "  }\n",
        "}\n",
        "const b = pick;\n",
    );
    const RENAMED: &str = concat!(
        "const renamed = 1;\n",
        "function f(x: number) {\n",
        "  switch (x) {\n",
        "    case 1: { renamed }\n",
        "    default: { renamed }\n",
        "  }\n",
        "}\n",
        "const b = renamed;\n",
    );
    let snapshot = snapshot_for(project(), URI, SWITCH);
    // Occurrences: the local, the case block, the default block,
    // the local's read.
    for caret in [0, 1, 2, 3] {
        assert_eq!(
            applied_rename(&snapshot, SWITCH, "pick", caret, "renamed"),
            RENAMED,
            "the case/default caret #{caret} renames the block's contents alone"
        );
    }

    // `case a ? b : c: { … }`: the case expression's ternary colon precedes the
    // clause's own colon, and the block is still a statement.
    const TERNARY_CASE: &str = concat!(
        "const pick = 1;\n",
        "function f(x: number) {\n",
        "  switch (x) {\n",
        "    case a ? b : c: { pick }\n",
        "  }\n",
        "}\n",
        "const tail = pick;\n",
    );
    const TERNARY_RENAMED: &str = concat!(
        "const renamed = 1;\n",
        "function f(x: number) {\n",
        "  switch (x) {\n",
        "    case a ? b : c: { renamed }\n",
        "  }\n",
        "}\n",
        "const tail = renamed;\n",
    );
    let snapshot = snapshot_for(project(), URI, TERNARY_CASE);
    for caret in [0, 1, 2] {
        assert_eq!(
            applied_rename(&snapshot, TERNARY_CASE, "pick", caret, "renamed"),
            TERNARY_RENAMED,
            "the ternary-case caret #{caret} renames the block's contents alone"
        );
    }
}

/// The genuine literal shapes the classification exists for keep their edit
/// shape: a ternary branch, a nested literal and an exported literal are still
/// objects, so the property direction rewrites the key (and keeps the local a
/// shorthand binds).
#[test]
fn the_ternary_and_nested_literal_shapes_are_unchanged() {
    const TERNARY: &str = concat!(
        "const pick = 1;\n",
        "const o = flag ? { pick } : { pick };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, TERNARY);
    // Occurrences: the local, the then-branch shorthand, the
    // else-branch shorthand, the local's read. Each branch is its own
    // literal, so the property direction rewrites that branch's key alone.
    assert_eq!(
        applied_rename(&snapshot, TERNARY, "pick", 1, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = flag ? { renamed: pick } : { pick };\n",
            "const b = pick;\n",
        ),
        "the then-branch keeps its literal shape"
    );
    assert_eq!(
        applied_rename(&snapshot, TERNARY, "pick", 2, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = flag ? { pick } : { renamed: pick };\n",
            "const b = pick;\n",
        ),
        "the else-branch keeps its literal shape"
    );

    const NESTED: &str = concat!(
        "const pick = 1;\n",
        "const o = { inner: { pick } };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, NESTED);
    assert_eq!(
        applied_rename(&snapshot, NESTED, "pick", 1, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = { inner: { renamed: pick } };\n",
            "const b = pick;\n",
        ),
        "a nested literal keeps its key colon"
    );

    // An exported literal is still a property: the rename fails closed on the
    // export edge instead of falling back to a same-named local.
    const EXPORTED: &str = concat!(
        "const pick = 1;\n",
        "export const o = { pick };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, EXPORTED);
    assert!(
        rename(&snapshot, URI, position_of(EXPORTED, "pick", 1), "renamed").is_err(),
        "an exported literal's property keeps the export-edge refusal"
    );
}

/// A `:`-preceded group **inside a structured method body** is placed exactly
/// like the same group at the same depth of a plain literal.
///
/// `` / (`d73a3b8`, "build structured object-literal member
/// nodes") replaced the parser's token-by-token skip of an object literal's
/// body with real member nodes: the literal the method returns is an
/// `ObjectExpression` of its own, and its `pick` is a `PropertyAssignment`.
/// The group is therefore *proven* an expression, and a caret on its key
/// renames the key.
///
/// The pre- expectation here was `Ok(None)` — "an unplaceable colon group
/// answers no edit". It described the flat body that no longer exists: the
/// parser skipped the body token by token, so a `:`-preceded brace in a method
/// body carried no statement/expression context and refusing was the only safe
/// answer. That reason is gone, and the refusal with it.
#[test]
fn a_colon_group_inside_a_structured_method_body_renames_the_key() {
    const NESTED: &str = concat!(
        "const o = {\n",
        "  m() {\n",
        "    return { a: { pick: 1 } };\n",
        "  },\n",
        "};\n",
    );
    let snapshot = snapshot_for(project(), URI, NESTED);
    assert_eq!(
        applied_rename(&snapshot, NESTED, "pick", 0, "renamed"),
        concat!(
            "const o = {\n",
            "  m() {\n",
            "    return { a: { renamed: 1 } };\n",
            "  },\n",
            "};\n",
        ),
        "the nested literal's key caret renames the key"
    );
    assert!(
        prepare_rename(&snapshot, URI, position_of(NESTED, "pick", 0)).is_some(),
        "the proven group is advertised: fail-closed was the flat body's answer"
    );
}

/// The **local direction** of a shorthand inside a structured method body:
/// `{ pick }` there is a `ShorthandPropertyAssignment` ( / ), the
/// same node a plain literal spells, so renaming the local `pick` keeps the
/// property key and expands the value — `{ pick: renamed }` — exactly as the
/// placeable shorthand does.
///
/// The pre- refusal existed because the flat body could not prove whether
/// the token was the local's read or a property key. The structured body
/// proves it, so the local direction answers its ordinary edit set instead.
#[test]
fn a_local_shorthand_rename_inside_a_structured_method_body_keeps_the_key() {
    const SRC: &str = concat!(
        "const pick = 1;\n",
        "const o = { m() { return { a: { pick } }; } };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SRC);
    // Occurrences: the local, the shorthand value, the local's read.
    for caret in [0, 2] {
        assert_eq!(
            applied_rename(&snapshot, SRC, "pick", caret, "renamed"),
            concat!(
                "const renamed = 1;\n",
                "const o = { m() { return { a: { pick: renamed } }; } };\n",
                "const b = renamed;\n",
            ),
            "the local caret #{caret} expands the shorthand and keeps the key"
        );
    }
    assert!(
        prepare_rename(&snapshot, URI, position_of(SRC, "pick", 0)).is_some(),
        "the local rename is advertised"
    );
}

/// The **property direction** over the same shorthand token: its caret writes
/// `{ renamed: pick }` and leaves the local — the identical edit the placeable
/// shorthand answers. The pre- refusal treated the token as a possible key
/// it could not prove; the structured body proves it ( / ).
#[test]
fn a_shorthand_caret_inside_a_structured_method_body_renames_the_key() {
    const SRC: &str = concat!(
        "const pick = 1;\n",
        "const o = { m() { return { a: { pick } }; } };\n",
        "const b = pick;\n",
    );
    let snapshot = snapshot_for(project(), URI, SRC);
    assert_eq!(
        applied_rename(&snapshot, SRC, "pick", 1, "renamed"),
        concat!(
            "const pick = 1;\n",
            "const o = { m() { return { a: { renamed: pick } }; } };\n",
            "const b = pick;\n",
        ),
        "the shorthand caret renames the key and leaves the local"
    );
    assert!(
        prepare_rename(&snapshot, URI, position_of(SRC, "pick", 1)).is_some(),
        "the shorthand key rename is advertised"
    );
}

/// The other direction of the same placement, and the boundary the shape reads
/// exist for: a **label's block** inside a structured method body is a
/// `BlockStatement` ( / ), not a literal, so the block's `pick` stays
/// the local's plain read. Every caret renames that read — `{ renamed }`, never
/// `{ pick: renamed }` or `{ renamed: pick }`, which would turn the read into a
/// label or give the local the property's name. Placement and the rename agree,
/// which is exactly what boundary requirement asks for on the
/// `outer: { pick }` shape.
#[test]
fn a_label_block_inside_a_structured_method_body_is_no_literal() {
    const SRC: &str = concat!(
        "const pick = 1;\n",
        "const o = { m() { outer: { pick } } };\n",
        "const b = pick;\n",
    );
    const RENAMED: &str = concat!(
        "const renamed = 1;\n",
        "const o = { m() { outer: { renamed } } };\n",
        "const b = renamed;\n",
    );
    let snapshot = snapshot_for(project(), URI, SRC);
    // Occurrences: the local, the block's read, the local's read.
    for caret in [0, 1, 2] {
        assert_eq!(
            applied_rename(&snapshot, SRC, "pick", caret, "renamed"),
            RENAMED,
            "the label block's read stays a read at caret #{caret}"
        );
        assert!(
            prepare_rename(&snapshot, URI, position_of(SRC, "pick", caret)).is_some(),
            "caret #{caret} of the placed block is advertised"
        );
    }
    assert!(
        !applied_rename(&snapshot, SRC, "pick", 1, "renamed").contains("pick: renamed"),
        "a label block never writes the property shape that would become a label"
    );
}

/// One edit of a rename as the occurrence of `needle` it rewrites, or the
/// occurrence an insertion abuts (`{ pick }` -> `{ pick: renamed }`) — a form
/// free of absolute coordinates, so a group in a plain literal and the same
/// group in a method body can be compared directly.
fn edit_shape(source: &str, range: lsp_types::Range, needle: &str) -> String {
    for (occurrence, offset) in whole_word_offsets(source, needle).into_iter().enumerate() {
        if word_range(source, offset, needle.len()) == range {
            return format!("{needle}#{occurrence}");
        }
        if range.start == range.end && range.start == position_at(source, offset + needle.len()) {
            return format!("{needle}#{occurrence}^");
        }
    }
    format!(
        "OTHER[{}:{}..{}:{}]",
        range.start.line, range.start.character, range.end.line, range.end.character
    )
}

/// The rename at `caret` as `(occurrence, new text)` pairs, sorted. A refusal
/// and a non-answer keep their own distinct shapes, so no comparison can pass
/// by treating either as an empty edit set.
fn rename_shape(
    snapshot: &AnalysisSnapshot,
    source: &str,
    caret: usize,
    needle: &str,
    new_name: &str,
) -> Vec<(String, String)> {
    match rename(snapshot, URI, position_of(source, needle, caret), new_name) {
        Ok(Some(edit)) => {
            let mut shape: Vec<(String, String)> = edit
                .changes
                .expect("changes are keyed per document")
                .into_values()
                .flatten()
                .map(|edit| (edit_shape(source, edit.range, needle), edit.new_text))
                .collect();
            shape.sort();
            shape
        }
        Ok(None) => vec![("NONE".to_string(), String::new())],
        Err(_) => vec![("ERROR".to_string(), String::new())],
    }
}

/// The equivalence the pre- expectations denied: a `:`-preceded group (and
/// the shorthand beside it) inside a **structured method body** answers exactly
/// what the same group at the same nesting depth of a plain literal answers.
///
/// Each pair below differs only by the `m() { return … }` wrapper, so every
/// caret's position-free edit shape — the occurrence it rewrites and the text
/// it writes — must be equal on both sides, and `prepareRename` must advertise
/// the same carets. A refusal on the method-body side, or a caret that fell
/// back to the other direction, cannot satisfy this.
#[test]
fn a_group_inside_a_structured_method_body_answers_like_the_placeable_control() {
    const PLAIN_KEY: &str = concat!(
        "const pick = 1;\n",
        "const o = { a: { pick: 1 } };\n",
        "const b = pick;\n",
    );
    const NESTED_KEY: &str = concat!(
        "const pick = 1;\n",
        "const o = { m() { return { a: { pick: 1 } }; } };\n",
        "const b = pick;\n",
    );
    const PLAIN_SHORTHAND: &str = concat!(
        "const pick = 1;\n",
        "const o = { a: { pick } };\n",
        "const b = pick;\n",
    );
    const NESTED_SHORTHAND: &str = concat!(
        "const pick = 1;\n",
        "const o = { m() { return { a: { pick } }; } };\n",
        "const b = pick;\n",
    );
    for (control_source, nested_source) in
        [(PLAIN_KEY, NESTED_KEY), (PLAIN_SHORTHAND, NESTED_SHORTHAND)]
    {
        let control = snapshot_for(project(), URI, control_source);
        let nested = snapshot_for(project(), URI, nested_source);
        // Occurrences: the local, the group's own token, the read.
        for caret in [0, 1, 2] {
            assert_eq!(
                rename_shape(&nested, nested_source, caret, "pick", "renamed"),
                rename_shape(&control, control_source, caret, "pick", "renamed"),
                "caret #{caret} of {nested_source:?} answers the control's edit shape"
            );
            assert_eq!(
                prepare_rename(&nested, URI, position_of(nested_source, "pick", caret)).is_some(),
                prepare_rename(&control, URI, position_of(control_source, "pick", caret)).is_some(),
                "caret #{caret} of {nested_source:?} is advertised like the control's"
            );
        }
    }
}

/// A previous property's call cannot supply the nested literal's signature.
/// Both property carets keep the nested receiver, and the outer same-named
/// property and its read stay separate.
#[test]
fn a_nested_literals_this_receiver_ignores_a_previous_property_call() {
    for prefix in ["", "a: f(x), ", "a: g.h(1), ", "a: f<T>(x), "] {
        let source = format!(
            "const o = {{ c: 0, {prefix}b: {{ c: 1, m() {{ return this.c; }} }} }};\nconst outside = o.c;\n"
        );
        let expected = format!(
            "const o = {{ c: 0, {prefix}b: {{ renamed: 1, m() {{ return this.renamed; }} }} }};\nconst outside = o.c;\n"
        );
        let snapshot = snapshot_for(project(), URI, &source);
        for caret in [1, 2] {
            assert_eq!(
                applied_rename(&snapshot, &source, "c", caret, "renamed"),
                expected,
                "prefix {prefix:?}, caret {caret}"
            );
            assert!(prepare_rename(&snapshot, URI, position_of(&source, "c", caret)).is_some());
        }
    }
}

// ================= the parameter declaration token ================

/// A function-like's parameter **declaration token** is the parameter binding's
/// own name, so every parameter renames from its declaration exactly as it does
/// from a use. Before the second and later parameters were read as an
/// object literal's **property key** — `, box:` is the same neighbourhood as
/// `{ a: 1, box: 2 }`'s key — and `prepareRename` answered `None` there while
/// the first parameter (no `,` before it) answered.
///
/// The matrix covers every parameter position, every spelling (annotation,
/// default, rest, destructuring — including a shorthand key that carries both a
/// default and a nested type literal, and a shorthand nested in another
/// shorthand's pattern) and every function-like (function declaration, function
/// expression, arrow — as a declarator and as a call argument — immediately
/// invoked function expression, method, object literal method, constructor); the
/// same defect reached a later declarator of a multi-declarator statement, which
/// is pinned beside it because one owner answers both. Each row asserts three
/// things: the declaration caret **advertises** a rename, the **applied text**
/// is the exact edit the row spells out, and the use-side caret answers that
/// same edit. "The two sides agree" is deliberately *not* the evidence: a wrong
/// edit is wrong on both sides, so every row names the text.
///
/// The shorthand **pattern** key is the row class that keeps its key while the
/// local is renamed (`{ box = 1 }` → `{ box: renamed = 1 }`), which the
/// reference spells out as its `prefixText`. Its detection has three halves, all
/// in the shared owner [`destructured_shorthand_key`]: the **shape** (the key
/// follows its group's `{` or a `,` and no `:` follows it), the **position** (the
/// group is a binding pattern, not a block), and the **scope** (the key is a name
/// the scope binds). Reading the pattern's *annotation* instead made
/// `function f(a, { box = 1 }: { box?: number })` fall back to a plain
/// replacement, rewriting the **key** into `{ renamed = 1 }` — bad code the
/// reference rejects with `TS2339`; and dropping the *position* made a
/// multi-declarator statement inside any brace scope expand into
/// `let a = 1, box: renamed = 2;` — bad code the reference rejects with `TS2304`.
/// The block rows below are that second half's counter-evidence, one per brace
/// scope (function body, `var`, bare module-level block, `case` body, a block
/// nested in a body, `static` block) plus the array pattern's plain element.
///
/// The classification itself lives in the shared owner of the question
/// ([`object_literal_property_name`], which asks the scope for a declared name
/// through `binding_at` rather than reading the neighbouring tokens).
#[test]
fn every_parameter_declaration_token_renames_like_its_use() {
    struct Row {
        source: &'static str,
        /// The declaration token's `box` occurrence and a use's.
        declaration: usize,
        use_site: usize,
        /// The **exact applied text** the declaration-side rename must produce.
        /// Every row pins the edit's *content* here: `None` is the plain
        /// replacement of every `box` token of the source, and a shorthand
        /// pattern key, which keeps the key it also spells
        /// (`{ box = 1 }` → `{ box: renamed = 1 }`), spells its expansion out.
        /// Comparing the two sides alone is **not** evidence — a wrong edit is
        /// wrong on both sides, so the assertion below names the text.
        applied: Option<&'static str>,
        shape: &'static str,
    }
    let rows = [
        Row {
            source: "function f(a: number, box: number) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "the second parameter of a function declaration",
        },
        Row {
            source: "function f(box: number, a: number) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "the first parameter (the control  measured)",
        },
        Row {
            source: "function f(a: number, box: number = 2) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later parameter with a default value",
        },
        Row {
            source: "function f(a: number, ...box: number[]) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a rest parameter",
        },
        Row {
            source: "function f(a: number, { box }: Holder) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: Some(
                "function f(a: number, { box: renamed }: Holder) {\n  return renamed;\n}\n",
            ),
            shape: "a destructured shorthand parameter",
        },
        Row {
            source: "const f = (a: number, box: number) => {\n  return box;\n};\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "an arrow's second parameter",
        },
        Row {
            source: "class C {\n  m(a: number, box: number) {\n    return box;\n  }\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a method's second parameter",
        },
        Row {
            source: "class C {\n  b: number = 0;\n  constructor(a: number, box: number) {\n    this.b = box;\n  }\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a constructor's second parameter",
        },
        Row {
            source: "class C {\n  m(a: number, box = 2) {\n    return box;\n  }\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a method's second parameter with an initializer",
        },
        Row {
            source: "let a = 1, box: number = 2;\nconst u = box;\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement (the same owner)",
        },
        Row {
            source: "const f = function (a: number, box: number) {\n  return box;\n};\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a function expression's second parameter",
        },
        Row {
            source: "const o = {\n  m(a: number, box: number) {\n    return box;\n  }\n};\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "an object literal method's second parameter",
        },
        Row {
            source: "function use(cb) {}\nuse((a: number, box: number) => {\n  return box;\n});\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "an arrow passed as a call argument",
        },
        Row {
            source: "(function (a: number, box: number) {\n  return box;\n})();\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "an immediately invoked function expression",
        },
        Row {
            source: "function f(a: number, { box = 1 }: { box?: number } = {}) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 2,
            applied: Some(
                "function f(a: number, { box: renamed = 1 }: { box?: number } = {}) {\n  return renamed;\n}\n",
            ),
            shape: "a destructured parameter whose shorthand carries a default and a nested type literal",
        },
        Row {
            source: "function f({ box = 1 }) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: Some("function f({ box: renamed = 1 }) {\n  return renamed;\n}\n"),
            shape: "an unannotated destructured parameter whose shorthand carries a default",
        },
        Row {
            source: "const { box = 1 }: { box?: number } = o;\nconst u = box;\n",
            declaration: 0,
            use_site: 2,
            applied: Some(
                "const { box: renamed = 1 }: { box?: number } = o;\nconst u = renamed;\n",
            ),
            shape: "a declarator's pattern key that carries a default under a nested type literal",
        },
        Row {
            source: "const { a: { box } } = o;\nconst u = box;\n",
            declaration: 0,
            use_site: 1,
            applied: Some("const { a: { box: renamed } } = o;\nconst u = renamed;\n"),
            shape: "a shorthand key nested in another shorthand's pattern",
        },
        // The **block** rows: the same `{`/`, name` neighbourhood inside a brace
        // scope whose group is no pattern. Every one of them must stay a plain
        // replacement — expanding would write `let a = 1, box: renamed = 2;`,
        // which the reference rejects with `TS2304`.
        Row {
            source: "function f() { let a = 1, box = 2; return box; }\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement in a function body",
        },
        Row {
            source: "function f() { var a = 1, box = 2; return box; }\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "the `var` spelling of the same statement in a function body",
        },
        Row {
            source: "{ let a = 1, box = 2;\n  const u = box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement in a bare module-level block",
        },
        Row {
            source: "function f(x) { switch (x) { case 1: let a = 1, box = 2; return box; } }\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement in a `case` body",
        },
        Row {
            source: "function f() { { let a = 1, box = 2; box; } }\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement in a block nested in a body",
        },
        Row {
            source: "class C { static { let a = 1, box = 2; box; } }\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later declarator of a multi-declarator statement in a static block",
        },
        // The element of an **array** pattern has the same `,` before it and is
        // still a plain binding: it must not expand.
        Row {
            source: "const [a, box] = xs;\nconst u = box;\n",
            declaration: 0,
            use_site: 1,
            applied: None,
            shape: "a later element of an array pattern (the neighbourhood's other sibling)",
        },
        // The **unreadable-annotation** variants the previous round left out of
        // the matrix — the class that was still rewritten into bad code.
        Row {
            source: "function f(a, { box = 1 }: {}) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: Some("function f(a, { box: renamed = 1 }: {}) {\n  return renamed;\n}\n"),
            shape: "a shorthand key under an empty type literal",
        },
        Row {
            source: "function f(a, { box = 1 }: ({ box?: number })) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 2,
            applied: Some(
                "function f(a, { box: renamed = 1 }: ({ box?: number })) {\n  return renamed;\n}\n",
            ),
            shape: "a shorthand key under a parenthesised type literal",
        },
        Row {
            source: "function f({ box = 1 }: { box?: number } = {}) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 2,
            applied: Some(
                "function f({ box: renamed = 1 }: { box?: number } = {}) {\n  return renamed;\n}\n",
            ),
            shape: "the first parameter of the same shape (the control for the later position)",
        },
        Row {
            source: "function f(a, { box }: { box?: number }) {\n  return box;\n}\n",
            declaration: 0,
            use_site: 2,
            applied: Some(
                "function f(a, { box: renamed }: { box?: number }) {\n  return renamed;\n}\n",
            ),
            shape: "a shorthand key with no default under a type literal",
        },
        Row {
            source: "const { box }: Box = o;\nconst u = box;\n",
            declaration: 0,
            use_site: 1,
            applied: Some("const { box: renamed }: Box = o;\nconst u = renamed;\n"),
            shape: "a declarator's shorthand key under a bare type name",
        },
        Row {
            source: "const [{ box }] = xs;\nconst u = box;\n",
            declaration: 0,
            use_site: 1,
            applied: Some("const [{ box: renamed }] = xs;\nconst u = renamed;\n"),
            shape: "a shorthand key whose group is an element of an array pattern",
        },
        Row {
            source: "for (const [a, { box }] of xs) {\n  box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: Some("for (const [a, { box: renamed }] of xs) {\n  renamed;\n}\n"),
            shape: "a shorthand key nested in a for-of array pattern",
        },
        Row {
            source: "try {} catch ({ box }) {\n  box;\n}\n",
            declaration: 0,
            use_site: 1,
            applied: Some("try {} catch ({ box: renamed }) {\n  renamed;\n}\n"),
            shape: "a catch binding's shorthand key",
        },
    ];
    for row in rows {
        let snapshot = snapshot_for(project(), URI, row.source);
        match prepare_rename(
            &snapshot,
            URI,
            position_of(row.source, "box", row.declaration),
        ) {
            Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }) => {
                assert_eq!(
                    range,
                    range_of(row.source, "box", row.declaration),
                    "{}: the advertised caret is the declaration token",
                    row.shape
                );
                assert_eq!(
                    placeholder, "box",
                    "{}: and the placeholder is the parameter's own spelling",
                    row.shape
                );
            }
            other => panic!(
                "{}: the declaration caret must advertise: {other:?}",
                row.shape
            ),
        }
        // The edit's **content**, spelled out: `None` is the plain replacement
        // of every `box` token, and a shorthand pattern key pins its expansion
        // (`{ box = 1 }` → `{ box: renamed = 1 }`). Asserting the two sides
        // against each other is not enough — a wrong edit is wrong on both.
        let expected = match row.applied {
            Some(applied) => applied.to_string(),
            None => row.source.replace("box", "renamed"),
        };
        assert_eq!(
            applied_rename(&snapshot, row.source, "box", row.declaration, "renamed"),
            expected,
            "{}: the declaration-side edit's applied text",
            row.shape
        );
        assert_eq!(
            applied_rename(&snapshot, row.source, "box", row.use_site, "renamed"),
            expected,
            "{}: the use-side answer is that same edit",
            row.shape
        );
    }
}

/// The token shapes that share the parameter neighbourhood keep the
/// classification must not disturb — the double-sided half of the fix, one
/// hermetic fixture per shape:
///
/// * an **object literal**'s key is the property symbol its own rule owns
///   (`R0-OBJECT-PROPERTY-SYMBOL`): its caret answers the key, and its edit set
///   is the key plus its accesses, never the same-named parameter;
/// * an **object type**'s member names nothing this layer models, so its caret
///   still answers `None` — turning it into a parameter name would produce an
///   edit for a token no declaration owns;
/// * a **`case` clause**'s expression reads the same-named local, so it joins the
///   binding's set rather than becoming a key of its own.
///
/// Every fixture also carries the same-named parameter, so each assertion is
/// about the two symbols staying apart and not about a name that occurs once.
#[test]
fn the_property_key_token_shapes_keep_their_classification() {
    // An object literal's key and access: `{ a: 1, box: 2 }` + `o.box`.
    const LITERAL: &str = concat!(
        "function f(a: number, box: number) {\n",
        "  return box;\n",
        "}\n",
        "const o = { a: 1, box: 2 };\n",
        "const read = o.box;\n",
    );
    let snapshot = snapshot_for(project(), URI, LITERAL);
    // `box` the parameter, its use, the literal's key, its access.
    assert!(
        prepare_rename(&snapshot, URI, position_of(LITERAL, "box", 2)).is_some(),
        "an object literal's key still advertises its own property symbol"
    );
    assert_eq!(
        applied_rename(&snapshot, LITERAL, "box", 2, "renamed"),
        LITERAL
            .replacen("box: 2", "renamed: 2", 1)
            .replacen("o.box", "o.renamed", 1),
        "the key's set is the key and its access, never the parameter"
    );
    assert_eq!(
        applied_rename(&snapshot, LITERAL, "box", 0, "renamed"),
        LITERAL
            .replacen("box: number", "renamed: number", 1)
            .replacen("return box;", "return renamed;", 1),
        "and the parameter's set is its declaration and its read"
    );

    // An object **type**'s member: the same token neighbourhood, no symbol.
    const TYPE_MEMBER: &str = concat!(
        "function f(a: number, box: number) {\n",
        "  return box;\n",
        "}\n",
        "type T = { a: number; box: number };\n",
    );
    let snapshot = snapshot_for(project(), URI, TYPE_MEMBER);
    assert!(
        prepare_rename(&snapshot, URI, position_of(TYPE_MEMBER, "box", 2)).is_none(),
        "an object type's member answers None, not the parameter"
    );
    assert_eq!(
        applied_rename(&snapshot, TYPE_MEMBER, "box", 0, "renamed"),
        TYPE_MEMBER
            .replacen("box: number", "renamed: number", 1)
            .replacen("return box;", "return renamed;", 1),
        "the parameter's set never reaches the type literal's member"
    );

    // A `case` clause's expression: a value read of the same-named parameter.
    const CASE: &str = concat!(
        "function f(x: number, box: number) {\n",
        "  switch (x) {\n",
        "    case box:\n",
        "      return box;\n",
        "  }\n",
        "  return 0;\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, CASE);
    assert_eq!(
        applied_rename(&snapshot, CASE, "box", 0, "renamed"),
        CASE.replacen("box: number", "renamed: number", 1)
            .replacen("case box:", "case renamed:", 1)
            .replacen("return box;", "return renamed;", 1),
        "a `case` clause's expression is the local it reads"
    );
}

/// A **statement label** and a parameter that spell the same name keep their own
/// symbols: the label's caret answers the label, the parameter's answers the
/// parameter, and neither rename rewrites the other — the label is excluded from
/// the property-name shape by the owner of labels, exactly as a declaration is
/// excluded by the owner of bindings.
#[test]
fn a_statement_label_and_a_parameter_stay_their_own_symbols() {
    const SOURCE: &str = concat!(
        "function f(box: number) {\n",
        "  box: for (;;) {\n",
        "    break box;\n",
        "  }\n",
        "  return box;\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, SOURCE);
    // `box` the parameter, the label, the `break`, the read.
    assert_eq!(
        applied_rename(&snapshot, SOURCE, "box", 0, "renamed"),
        SOURCE
            .replacen("function f(box: number)", "function f(renamed: number)", 1)
            .replacen("return box;", "return renamed;", 1),
        "the parameter's set is its declaration and its read"
    );
    assert_eq!(
        applied_rename(&snapshot, SOURCE, "box", 1, "renamed"),
        SOURCE
            .replacen("box: for", "renamed: for", 1)
            .replacen("break box;", "break renamed;", 1),
        "the label's set is the label and its `break`"
    );
}

// ------------------------------------------------- ArkUI `this`

/// The issue's reproduction, verbatim: a `@Component` struct whose field and
/// method are read directly inside a `Column` sub-block and again inside the
/// arrow callback of an attribute call on `Button`.
const ARKUI_REPRO: &str = concat!(
    "@Entry\n",
    "@Component\n",
    "struct Panel {\n",
    "  @State count: number = 0;\n",
    "  bump(step: number): void {}\n",
    "  build() {\n",
    "    Column() {\n",
    "      Text(this.count);\n",
    "      this.bump(1);\n",
    "      Button('x').onClick(() => { this.count++; this.bump(1); });\n",
    "    }\n",
    "  }\n",
    "}\n",
);

/// An exact UTF-16 range as the editor receives it: line and character numbers
/// written out, never re-derived from the source.
fn utf16(line: u32, start: u32, end: u32) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position {
            line,
            character: start,
        },
        end: lsp_types::Position {
            line,
            character: end,
        },
    }
}

/// The ranges and kinds `document_highlight` answers at `needle#occurrence`.
fn highlights_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(lsp_types::Range, Option<lsp_types::DocumentHighlightKind>)> {
    arkts_lsp::features::highlight::document_highlight(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
    )
    .into_iter()
    .map(|highlight| (highlight.range, highlight.kind))
    .collect()
}

/// Every whole-word `needle` occurrence of `source`, as a sorted range list: the
/// expected occurrence set of a member whose identifier those occurrences spell
/// (`count` finds the `count` of every `this.count`).
fn occurrences_of_needle(source: &str, needle: &str) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> = (0..source.matches(needle).count())
        .map(|occurrence| range_of(source, needle, occurrence))
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The issue's exact matrix, field half: the declaration, the `Column` sub-block
/// read and the arrow-callback read form **one** occurrence set, in the exact
/// UTF-16 ranges the editor sees, from either end of the query.
///
/// Before the fix the two sub-block reads were `Receiver::Different`: the
/// declaration answered itself alone, so `rename` from the declaration produced
/// a one-edit WorkspaceEdit that left both uses spelling the old name.
#[test]
fn an_arkui_sub_block_keeps_the_field_occurrence_set_complete() {
    let snapshot = snapshot_for(project(), URI, ARKUI_REPRO);
    let declaration = utf16(3, 9, 14);
    let sub_block_read = utf16(7, 16, 21);
    let arrow_write = utf16(9, 39, 44);
    let expected = vec![declaration, sub_block_read, arrow_write];
    // `count` is the declaration, the `Text(this.count)` read and the
    // `this.count++` write inside the arrow.
    for occurrence in [0usize, 1, 2] {
        assert_eq!(
            reference_ranges(&snapshot, ARKUI_REPRO, "count", occurrence),
            expected,
            "count #{occurrence}: the declaration and both sub-block spellings"
        );
        assert_eq!(
            rename_ranges(&snapshot, ARKUI_REPRO, "count", occurrence),
            expected,
            "count #{occurrence}: rename rewrites exactly the reference set"
        );
        assert_eq!(
            definition_at(&snapshot, ARKUI_REPRO, "count", occurrence),
            Some(location(ARKUI_REPRO, "count", 0)),
            "count #{occurrence}: every spelling jumps to the declaration"
        );
        assert_eq!(
            highlights_at(&snapshot, ARKUI_REPRO, "count", occurrence),
            vec![
                (declaration, Some(lsp_types::DocumentHighlightKind::WRITE)),
                (sub_block_read, Some(lsp_types::DocumentHighlightKind::READ)),
                (arrow_write, Some(lsp_types::DocumentHighlightKind::WRITE)),
            ],
            "count #{occurrence}: one write for the field and one per `++`"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, ARKUI_REPRO, "count", 1, "hits"),
        concat!(
            "@Entry\n",
            "@Component\n",
            "struct Panel {\n",
            "  @State hits: number = 0;\n",
            "  bump(step: number): void {}\n",
            "  build() {\n",
            "    Column() {\n",
            "      Text(this.hits);\n",
            "      this.bump(1);\n",
            "      Button('x').onClick(() => { this.hits++; this.bump(1); });\n",
            "    }\n",
            "  }\n",
            "}\n",
        ),
        "the applied edit renames the declaration and both sub-block uses"
    );
}

/// The method half of the same matrix: `bump` is a member whose spellings are a
/// declaration, a call inside the sub-block and a call inside the arrow.
#[test]
fn an_arkui_sub_block_keeps_the_method_occurrence_set_complete() {
    let snapshot = snapshot_for(project(), URI, ARKUI_REPRO);
    let declaration = utf16(4, 2, 6);
    let sub_block_call = utf16(8, 11, 15);
    let arrow_call = utf16(9, 53, 57);
    let expected = vec![declaration, sub_block_call, arrow_call];
    for occurrence in [0usize, 1, 2] {
        assert_eq!(
            reference_ranges(&snapshot, ARKUI_REPRO, "bump", occurrence),
            expected,
            "bump #{occurrence}: the declaration and both calls"
        );
        assert_eq!(
            rename_ranges(&snapshot, ARKUI_REPRO, "bump", occurrence),
            expected,
            "bump #{occurrence}: rename rewrites exactly the reference set"
        );
        assert_eq!(
            definition_at(&snapshot, ARKUI_REPRO, "bump", occurrence),
            Some(location(ARKUI_REPRO, "bump", 0)),
            "bump #{occurrence}: every call jumps to the method"
        );
        assert_eq!(
            highlights_at(&snapshot, ARKUI_REPRO, "bump", occurrence),
            vec![
                (declaration, Some(lsp_types::DocumentHighlightKind::WRITE)),
                (sub_block_call, Some(lsp_types::DocumentHighlightKind::READ)),
                (arrow_call, Some(lsp_types::DocumentHighlightKind::READ)),
            ],
            "bump #{occurrence}: one write for the declaration, reads at the calls"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, ARKUI_REPRO, "bump", 2, "advance"),
        concat!(
            "@Entry\n",
            "@Component\n",
            "struct Panel {\n",
            "  @State count: number = 0;\n",
            "  advance(step: number): void {}\n",
            "  build() {\n",
            "    Column() {\n",
            "      Text(this.count);\n",
            "      this.advance(1);\n",
            "      Button('x').onClick(() => { this.count++; this.advance(1); });\n",
            "    }\n",
            "  }\n",
            "}\n",
        ),
        "the applied edit renames a call site and every other spelling"
    );
}

/// Sample project: a successful private-method rename must not leave the
/// `this` call in the component's click callback at its old spelling.
#[test]
fn a_private_arkui_method_rename_includes_the_click_callback() {
    let source = concat!(
        "@Component\nstruct DemoComponent {\n",
        "  private jumpToFeature(bundle: string, ability: string): void {}\n",
        "  build() {\n    Column() {\n",
        "      Button('open').onClick(() => { this.jumpToFeature('app', 'Main'); });\n",
        "    }\n  }\n}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let expected = vec![
        range_of(source, "jumpToFeature", 0),
        range_of(source, "jumpToFeature", 1),
    ];
    for occurrence in 0..2 {
        assert_eq!(
            reference_ranges(&snapshot, source, "jumpToFeature", occurrence),
            expected
        );
        assert_eq!(
            rename_ranges(&snapshot, source, "jumpToFeature", occurrence),
            expected
        );
        let applied = applied_rename(
            &snapshot,
            source,
            "jumpToFeature",
            occurrence,
            "launchFeature",
        );
        assert!(!applied.contains("jumpToFeature"));
        assert!(applied.contains("private launchFeature("));
        assert!(applied.contains("this.launchFeature("));
    }
}

/// Every sub-block shape the same `this` must reach: a `build()`-direct
/// expression, an ordinary member method, a template interpolation, nested
/// `Row`/`Column` components, an `if` head and body, and a `ForEach` callback.
///
/// The set is asserted as **one** list from the declaration: a shape that
/// answered `Different` would drop out of it silently, which is exactly the
/// regression this fixture catches.
#[test]
fn every_arkui_sub_block_shape_reaches_the_enclosing_this() {
    let source = concat!(
        "@Entry\n",
        "@Component\n",
        "struct Panel {\n",
        "  @State count: number = 0;\n",
        "  total(): number {\n",
        "    return this.count;\n",
        "  }\n",
        "  build() {\n",
        "    this.count++;\n",
        "    Column() {\n",
        "      Text(`${this.count}`);\n",
        "      Row() {\n",
        "        Column() {\n",
        "          Text(this.count);\n",
        "        }\n",
        "      }\n",
        "    }\n",
        "    if (this.count > 0) {\n",
        "      Text(this.count);\n",
        "    }\n",
        "    ForEach([1], (item: number) => {\n",
        "      Text(this.count);\n",
        "    });\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let expected = occurrences_of_needle(source, "count");
    assert_eq!(
        expected.len(),
        8,
        "the fixture spells seven sub-block reads plus the declaration"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0),
        expected,
        "the member method, the build-direct write, the template, the nested \
         components, the `if` head/body and the `ForEach` callback all join the \
         declaration's set"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "count", 1),
        expected,
        "a rename from a sub-block use rewrites the same complete set"
    );
    assert_eq!(
        definition_at(&snapshot, source, "count", 3),
        Some(location(source, "count", 0)),
        "the deeply nested component body jumps to the field"
    );
    assert_eq!(
        highlights_at(&snapshot, source, "count", 0).len(),
        expected.len(),
        "highlight covers the same tokens"
    );
}

/// `@ComponentV2` and the Builder family, item by item: `@Local`/`@Param`
/// members and a `@Builder`/`@LocalBuilder` method body each keep their own
/// identity inside the component body they are written in.
#[test]
fn component_v2_and_builder_members_keep_their_identity() {
    let source = concat!(
        "@ComponentV2\n",
        "struct Card {\n",
        "  @Local count: number = 0;\n",
        "  @Param title: string = '';\n",
        "  @Builder badge() {\n",
        "    Column() { Text(this.count); }\n",
        "  }\n",
        "  @LocalBuilder localBadge() {\n",
        "    Row() { Text(this.title); }\n",
        "  }\n",
        "  build() {\n",
        "    Column() {\n",
        "      this.badge();\n",
        "      this.localBadge();\n",
        "      if (this.count > 0) {\n",
        "        Text(`${this.count}`);\n",
        "      }\n",
        "      ForEach([1], (item: number) => {\n",
        "        Text(this.title);\n",
        "      });\n",
        "      Row() {\n",
        "        Column() { Text(this.count); }\n",
        "      }\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // The `@Local` field: the declaration, the `@Builder` body, the `if` head,
    // the template interpolation and the nested `Row`/`Column`.
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0),
        vec![
            utf16(2, 9, 14),
            utf16(5, 25, 30),
            utf16(14, 15, 20),
            utf16(15, 21, 26),
            utf16(21, 29, 34),
        ],
        "@Local count: every `@Builder`/conditional/template/nested spelling"
    );
    // The `@Param` field: the declaration, the `@LocalBuilder` body and the
    // `ForEach` callback.
    assert_eq!(
        reference_ranges(&snapshot, source, "title", 0),
        vec![utf16(3, 9, 14), utf16(8, 22, 27), utf16(18, 18, 23)],
        "@Param title: the `@LocalBuilder` body and the loop callback"
    );
    // A `@Builder` method is a member like any other: declaration plus call.
    assert_eq!(
        reference_ranges(&snapshot, source, "badge", 0),
        vec![utf16(4, 11, 16), utf16(12, 11, 16)],
        "@Builder badge: the declaration and `this.badge()`"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "localBadge", 0),
        vec![utf16(7, 16, 26), utf16(13, 11, 21)],
        "@LocalBuilder localBadge: the declaration and `this.localBadge()`"
    );
    assert_eq!(
        applied_rename(&snapshot, source, "badge", 1, "insignia"),
        concat!(
            "@ComponentV2\n",
            "struct Card {\n",
            "  @Local count: number = 0;\n",
            "  @Param title: string = '';\n",
            "  @Builder insignia() {\n",
            "    Column() { Text(this.count); }\n",
            "  }\n",
            "  @LocalBuilder localBadge() {\n",
            "    Row() { Text(this.title); }\n",
            "  }\n",
            "  build() {\n",
            "    Column() {\n",
            "      this.insignia();\n",
            "      this.localBadge();\n",
            "      if (this.count > 0) {\n",
            "        Text(`${this.count}`);\n",
            "      }\n",
            "      ForEach([1], (item: number) => {\n",
            "        Text(this.title);\n",
            "      });\n",
            "      Row() {\n",
            "        Column() { Text(this.count); }\n",
            "      }\n",
            "    }\n",
            "  }\n",
            "}\n",
        ),
        "the `@Builder` rename keeps the decorator, rewrites the declaration and \
         the call, and leaves `@LocalBuilder localBadge` alone"
    );
}

/// A `@BuilderParam` member and the trailing block a caller passes to it: the
/// block is written in the **caller's** body, so its `this` is the caller's
/// instance — the walk answers the lexically enclosing struct, which is also
/// what ArkUI's builder-parameter expansion does.
#[test]
fn a_builder_param_member_and_its_trailing_block_keep_the_caller_this() {
    let source = concat!(
        "@ComponentV2\n",
        "struct Panel {\n",
        "  @Local count: number = 0;\n",
        "  @BuilderParam content: () => void;\n",
        "  build() {\n",
        "    Column() {\n",
        "      this.content();\n",
        "    }\n",
        "  }\n",
        "}\n",
        "@Entry\n",
        "@ComponentV2\n",
        "struct Page {\n",
        "  @Local count: number = 1;\n",
        "  build() {\n",
        "    Panel() {\n",
        "      Text(this.count);\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        reference_ranges(&snapshot, source, "content", 0),
        vec![utf16(3, 16, 23), utf16(6, 11, 18)],
        "@BuilderParam content: the declaration and `this.content()`"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0),
        vec![utf16(2, 9, 14)],
        "Panel's own `count` is unused: the caller's block never binds it"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 1),
        vec![utf16(13, 9, 14), utf16(16, 16, 21)],
        "the caller's block reads the caller's `count`"
    );
}

/// The shapes that must **not** join a struct member's set, even inside the
/// component body: a nested plain `function` (dynamic `this`), an object
/// literal's method (the literal's `this`) and another struct's same-named
/// member. Each answers no declaration, no reference and no edit — and the
/// member's own rename leaves their spellings untouched.
#[test]
fn arkui_this_does_not_leak_into_nested_functions_literals_or_other_structs() {
    let source = concat!(
        "struct Panel {\n",
        "  count: number = 0;\n",
        "  build() {\n",
        "    Column() {\n",
        "      Text(this.count);\n",
        "      function helper() { return this.count; }\n",
        "      const literal = { m() { return this.count; } };\n",
        "    }\n",
        "  }\n",
        "}\n",
        "struct Decoy {\n",
        "  count: number = 0;\n",
        "  build() { Text(this.count); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0),
        vec![utf16(1, 2, 7), utf16(4, 16, 21)],
        "the struct's own `this` reaches the component body and nothing else"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 4),
        vec![utf16(11, 2, 7), utf16(12, 22, 27)],
        "the other struct's member set is disjoint"
    );
    // `count` is the component-body read, is inside `function helper`,
    //  inside the literal's method, the other struct's declaration.
    for occurrence in [2usize, 3] {
        assert_eq!(
            definition_at(&snapshot, source, "count", occurrence),
            None,
            "count #{occurrence}: a `this` another construct binds answers no declaration"
        );
        assert_eq!(
            reference_ranges(&snapshot, source, "count", occurrence),
            Vec::new(),
            "count #{occurrence}: and joins no occurrence set"
        );
        assert_eq!(
            rename_ranges(&snapshot, source, "count", occurrence),
            Vec::new(),
            "count #{occurrence}: and produces no edit"
        );
        assert_eq!(
            highlights_at(&snapshot, source, "count", occurrence),
            Vec::new(),
            "count #{occurrence}: and highlights nothing"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, source, "count", 1, "hits"),
        concat!(
            "struct Panel {\n",
            "  hits: number = 0;\n",
            "  build() {\n",
            "    Column() {\n",
            "      Text(this.hits);\n",
            "      function helper() { return this.count; }\n",
            "      const literal = { m() { return this.count; } };\n",
            "    }\n",
            "  }\n",
            "}\n",
            "struct Decoy {\n",
            "  count: number = 0;\n",
            "  build() { Text(this.count); }\n",
            "}\n",
        ),
        "a rename of one struct's member leaves the function, the literal and \
         the other struct alone"
    );
}

/// A member rename refuses when it cannot prove the set complete: a same-named
/// member read whose receiver the model cannot place
/// ([`RenameError::IncompleteProject`]) must not become a partial edit — the
/// failure mode the pre-fix ArkUI hole exhibited silently.
#[test]
fn a_member_rename_refuses_when_a_same_named_read_cannot_be_placed() {
    let source = concat!(
        "struct Panel {\n",
        "  count: number = 0;\n",
        "  build() {\n",
        "    Column() {\n",
        "      Text(this.count);\n",
        "      Text(make().count);\n",
        "    }\n",
        "  }\n",
        "}\n",
        "function make(): unknown { return 0; }\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // The provable half of the set is still answered.
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0),
        vec![utf16(1, 2, 7), utf16(4, 16, 21)],
        "the provable occurrences are the declaration and the `this` read"
    );
    // The edit itself is refused, with the use site named.
    match rename(&snapshot, URI, position_of(source, "count", 0), "renamed") {
        Err(RenameError::IncompleteProject(message)) => assert_eq!(
            message.0,
            concat!(
                "cannot rename 'count': the access at ",
                "file:///workspace/project/entry/src/main/ets/pages/Index.ets:5+18 ",
                "cannot be resolved to this member, so the edit set would leave ",
                "it stale; member rename is limited to members whose every ",
                "same-named access resolves to the type body",
            ),
            "the refusal names the undecided use site"
        ),
        other => panic!("the incomplete set must be refused, got {other:?}"),
    }
}

/// Editing and closing/reopening: the identity is a function of the current
/// text, never of a set a previous text produced.
#[test]
fn an_arkui_member_identity_follows_edits_and_survives_reopen() {
    let before = concat!(
        "struct Panel {\n",
        "  count: number = 0;\n",
        "  build() {\n",
        "    Column() {\n",
        "      Text(this.count);\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let after = concat!(
        "struct Panel {\n",
        "  count: number = 0;\n",
        "  build() {\n",
        "    Column() {\n",
        "      Text(this.count);\n",
        "      Button('x').onClick(() => { this.count++; });\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, before));
    let snapshot = host.snapshot();
    assert_eq!(
        reference_ranges(&snapshot, before, "count", 0).len(),
        2,
        "the opened document answers its own set"
    );
    let change = lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: after.to_string(),
    };
    host.change(URI, 2, &[change]).expect("the edit applies");
    let snapshot = host.snapshot();
    assert_eq!(
        reference_ranges(&snapshot, after, "count", 0),
        vec![utf16(1, 2, 7), utf16(4, 16, 21), utf16(5, 39, 44)],
        "the arrow use the edit added joins the set at its new range"
    );
    assert_eq!(
        definition_at(&snapshot, after, "count", 2),
        Some(location(after, "count", 0)),
        "the added sub-block use resolves through the new text"
    );
    assert!(host.close(URI), "the document was open");
    host.open(Document::from_lsp(URI, "arkts", 3, after));
    let snapshot = host.snapshot();
    assert_eq!(
        reference_ranges(&snapshot, after, "count", 0),
        vec![utf16(1, 2, 7), utf16(4, 16, 21), utf16(5, 39, 44)],
        "a reopen answers the reopened text, not a stale set"
    );
    let revert = lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: before.to_string(),
    };
    host.change(URI, 4, &[revert]).expect("the revert applies");
    let snapshot = host.snapshot();
    assert_eq!(
        reference_ranges(&snapshot, before, "count", 0).len(),
        2,
        "reverting the edit reverts the set: no identity outlives its text"
    );
}

/// Non-ASCII text on the same line: the answered ranges are **UTF-16 columns**,
/// not byte offsets. `'中文'` occupies two UTF-16 units and six bytes, so a byte
/// column would report the `café` member two columns late.
#[test]
fn an_arkui_member_range_is_a_utf16_column_even_after_wide_and_non_ascii_text() {
    let source = concat!(
        "struct Panel {\n",
        "  café: string = '中';\n",
        "  build() {\n",
        "    Column() {\n",
        "      Text('中文'); Text(this.café);\n",
        "    }\n",
        "  }\n",
        "}\n",
        "struct Decoy {\n",
        "  café: string = '中';\n",
        "  build() { Text(this.café); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        reference_ranges(&snapshot, source, "café", 0),
        vec![utf16(1, 2, 6), utf16(4, 28, 32)],
        "the member after `'中文'); ` sits at UTF-16 column 28, not the byte \
         offset 32"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "café", 2),
        vec![utf16(9, 2, 6), utf16(10, 22, 26)],
        "a same-named member of another struct stays disjoint"
    );
    assert_eq!(
        definition_at(&snapshot, source, "café", 1),
        Some(location(source, "café", 0)),
        "the non-ASCII member still resolves by identity"
    );
}

/// The same-name interference between two structs, read through the three
/// consumers that return an answer without an edit: `completion` lists only the
/// enclosing struct's members, `hover` renders that struct's own documentation,
/// and `signature help` labels the callee with that struct's own parameter list.
/// All three are compared against `definition` on the same token, so a consumer
/// can never describe a different member than the navigation axis proves.
#[test]
fn arkui_consumers_agree_with_the_member_identity_under_same_name_interference() {
    let source = concat!(
        "struct Alpha {\n",
        "  /** alpha field docs */\n",
        "  count: string = '';\n",
        "  /** alpha method docs */\n",
        "  bump(label: string): void {}\n",
        "  alphaOnly(): void {}\n",
        "  build() {\n",
        "    Column() {\n",
        "      this.alphaOnly();\n",
        "      this.bump('a');\n",
        "      Text(this.count);\n",
        "    }\n",
        "  }\n",
        "}\n",
        "struct Beta {\n",
        "  /** beta field docs */\n",
        "  count: number = 0;\n",
        "  /** beta method docs */\n",
        "  bump(level: number, extra: boolean): void {}\n",
        "  betaOnly(): void {}\n",
        "  build() {\n",
        "    this.betaOnly();\n",
        "    this.bump(1, true);\n",
        "    Text(this.count);\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // --- completion: the receiver's own member table, both sides.
    let labels = |at: usize| -> Vec<String> {
        arkts_lsp::features::completion::completion(&snapshot, URI, position_at(source, at))
            .into_iter()
            .map(|item| item.filter_text.unwrap_or(item.label))
            .collect()
    };
    let alpha_dot = offset_of(source, "this.alphaOnly", 0) + "this.".len();
    assert_eq!(
        labels(alpha_dot),
        ["count", "bump", "alphaOnly", "build"],
        "the component body's `this.` lists Alpha's members, never Beta's"
    );
    let beta_dot = offset_of(source, "this.betaOnly", 0) + "this.".len();
    assert_eq!(
        labels(beta_dot),
        ["count", "bump", "betaOnly", "build"],
        "and Beta's `this.` lists Beta's, so the split is not a first-name win"
    );
    // --- hover: the member's own documentation, from the body it belongs to.
    let hovered = |needle: &str, occurrence: usize| -> String {
        match arkts_lsp::features::hover::hover(
            &snapshot,
            URI,
            position_of(source, needle, occurrence),
        )
        .expect("the member answers a hover")
        .contents
        {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => panic!("hover uses markdown contents, got {other:?}"),
        }
    };
    assert_eq!(
        hovered("count", 1),
        "```ets\n(property) Alpha.count: string\n```\n\nalpha field docs\n\n\
         declared at line 2, character 2",
        "Alpha's component-body read renders Alpha's field documentation"
    );
    assert_eq!(
        hovered("count", 3),
        "```ets\n(property) Beta.count: number\n```\n\nbeta field docs\n\n\
         declared at line 16, character 2",
        "Beta's build-direct read renders Beta's field documentation"
    );
    assert_eq!(
        hovered("bump", 1),
        "```ets\n(method) Alpha.bump(label: string): void\n```\n\nalpha method docs\n\n\
         declared at line 4, character 2",
        "the method hover follows the same identity"
    );
    assert_eq!(
        hovered("bump", 3),
        "```ets\n(method) Beta.bump(level: number, extra: boolean): void\n```\n\nbeta method docs\n\n\
         declared at line 18, character 2",
        "and so does the other struct's method"
    );
    // --- signature help: the callee's own parameter list.
    let signature_of = |at: usize| -> lsp_types::SignatureHelp {
        arkts_lsp::features::signature_help::signature_help(&snapshot, URI, position_at(source, at))
            .expect("the callee answers a signature")
    };
    let alpha_call = offset_of(source, "this.bump('a'", 0) + "this.bump(".len();
    let alpha = signature_of(alpha_call);
    assert_eq!(
        alpha
            .signatures
            .iter()
            .map(|signature| signature.label.as_str())
            .collect::<Vec<_>>(),
        ["bump(label: string)"],
        "the component-body call labels Alpha's `bump`"
    );
    assert_eq!(alpha.active_parameter, Some(0));
    let beta_call = offset_of(source, "this.bump(1", 0) + "this.bump(".len() + 2;
    let beta = signature_of(beta_call);
    assert_eq!(
        beta.signatures
            .iter()
            .map(|signature| signature.label.as_str())
            .collect::<Vec<_>>(),
        ["bump(level: number, extra: boolean)"],
        "the build-direct call labels Beta's `bump`, not the file's first"
    );
    assert_eq!(
        beta.active_parameter,
        Some(1),
        "the caret in the second argument reports the second parameter"
    );
    // --- and all of it agrees with the navigation axis on the same tokens.
    assert_eq!(
        definition_at(&snapshot, source, "count", 1),
        Some(location(source, "count", 0)),
        "Alpha's sub-block read names Alpha's declaration"
    );
    assert_eq!(
        definition_at(&snapshot, source, "count", 3),
        Some(location(source, "count", 2)),
        "Beta's read names Beta's declaration"
    );
    assert_eq!(
        definition_at(&snapshot, source, "bump", 3),
        Some(location(source, "bump", 2)),
        "and so does the method call"
    );
}

/// Truncated input: the parser keeps the component node and its block, so the
/// identity a half-typed file answers is the same one the complete file answers —
/// and a damaged file whose member declaration is gone binds nothing rather than
/// inventing a declaration.
#[test]
fn a_truncated_arkui_component_body_binds_its_member_and_never_invents_one() {
    let truncated = "struct Panel {\n  count: number = 0;\n  build() {\n    Column() {\n      Text(this.count);\n";
    let snapshot = snapshot_for(project(), URI, truncated);
    assert_eq!(
        reference_ranges(&snapshot, truncated, "count", 0),
        vec![utf16(1, 2, 7), utf16(4, 16, 21)],
        "the sub-block read keeps its identity in an unterminated file"
    );
    // `definition` from a use inside the truncated body answers nothing: the
    // anchor's declaration read needs the enclosing body's recorded span, which
    // a file that ends mid-body has not got. That limitation is the truncated
    // input's own and not this member's — the same file with a `class` in place
    // of the `struct` answers nothing there either — so the assertion pins that
    // the read-only jump fails closed instead of naming another declaration.
    assert_eq!(
        definition_at(&snapshot, truncated, "count", 1),
        None,
        "a truncated body fails the jump closed, never to a wrong declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, truncated, "count", 0).len(),
        2,
        "a rename still rewrites both spellings (no silent hole)"
    );
    // The declaration is gone: the member read must answer nothing at all.
    let without_declaration =
        "struct Panel {\n  build() {\n    Column() {\n      Text(this.count);\n";
    let snapshot = snapshot_for(project(), URI, without_declaration);
    assert_eq!(
        reference_ranges(&snapshot, without_declaration, "count", 0),
        Vec::new(),
        "no declaration, no occurrence set"
    );
    assert_eq!(
        definition_at(&snapshot, without_declaration, "count", 0),
        None,
        "and no invented declaration"
    );
}
