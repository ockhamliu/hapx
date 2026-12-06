//! Nested-scope occurrence binding (gap plan task N1 follow-up): identifier
//! occurrences declared *inside* function/method bodies and nested blocks
//! resolve to their own declaration, and only to it.
//!
//! The tests drive the same public feature entry points the server dispatch
//! uses (`definition`, `references`, `rename`/`prepare_rename`,
//! `document_highlight`) over one synthetic project and one open document, so
//! every assertion is an exact UTF-16 location — no normalization and no
//! protocol layer in between.
//!
//! Coverage per the repository test contract: success (parameters of every
//! shape, `let`/`const`/`var` locals, nested functions and closures, block,
//! switch and loop scopes, `catch`, destructuring, arrow and function
//! expressions, method bodies, local type aliases and type parameters);
//! boundary (inner vs outer shadowing, sibling scopes that must not merge, a
//! local that is also a top-level export, carets on declarations and uses,
//! references with and without the declaration, write/read highlight kinds,
//! UTF-16 behind a non-BMP character); failure (unresolved names and unbindable
//! positions stay silent; keywords and string/comment/template text never
//! rename); recovery (damaged nested declarations keep the healthy bindings, an
//! unclosed body finds its enclosing scopes, repeated queries are identical);
//! preservation (cross-file references/rename, import bindings and member
//! accesses keep their contract).
//!
//! # Probe evidence
//!
//! The expectations were verified against the committed DevEco `26.0.0.821`
//! reference (`standardIndex.js`, same build as
//! `tests/reference/lsp/standard_lsp_baseline.json`) with a read-only,
//! deliberately uncommitted one-off driver; every finding matched an assertion
//! here (declaration carets answer the whole set, shadowed and sibling scopes
//! stay disjoint, destructuring binds every leaf but not the property key).
//!
//! One reference divergence is deliberately left unasserted: `definition` on
//! a *shorthand* destructured leaf's own declaration token (`{ plain }`)
//! answers nothing in the reference while a renamed leaf (`{ renamed: alias
//! }`) self-defines; this crate self-defines both, and the reference's
//! `references`/`documentHighlight` sets — the occurrence contract this suite
//! owns — are identical either way.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{InvalidRename, RenameError, prepare_rename, rename};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::Document;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// The three protocol highlight kinds, named locally for readable vectors.
const WRITE: lsp_types::DocumentHighlightKind = lsp_types::DocumentHighlightKind::WRITE;
const READ: lsp_types::DocumentHighlightKind = lsp_types::DocumentHighlightKind::READ;

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "nested-scope-navigation".to_string(),
    })
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::snapshot_for (arity or return type).
/// The snapshot of one open document, over a **preloaded** project: the
/// document is the module-less project's only check target, so the file table
/// is provably the whole project and a rename of an exported declaration is
/// allowed to answer (the fail-closed rename rule / `R0-RENAME-SAFETY`). Without the preload
/// the same rename is refused, which is the behavior `rename_closure_safety.rs`
/// pins.
fn snapshot_for(source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the open document is the project: {:?}",
        host.input_completeness()
    );
    host.snapshot()
}

// ---------------------------------------------------------------- helpers

fn location(source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

/// The ranges `textDocument/references` answers for the caret on the
/// `occurrence`-th spelling of `needle`.
fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    include_declaration: bool,
) -> Vec<lsp_types::Range> {
    references(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        include_declaration,
    )
    .into_iter()
    .map(|found| found.range)
    .collect()
}

/// The `(range, kind)` pairs `textDocument/documentHighlight` answers.
fn highlights(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(lsp_types::Range, lsp_types::DocumentHighlightKind)> {
    document_highlight(snapshot, URI, position_of(source, needle, occurrence))
        .into_iter()
        .map(|highlight| {
            (
                highlight.range,
                highlight.kind.expect("every highlight carries a kind"),
            )
        })
        .collect()
}

/// The ranges a rename from the caret on `needle` rewrites in the document.
fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let edit = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flat_map(|edits| edits.into_iter().map(|edit| edit.range))
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

// ---------------------------------------------------------------- sources

/// Plain, optional, default, and rest parameters with body uses.
const SOURCES_PARAMETERS: &str = concat!(
    "function outer(alpha: number, beta = 1, gamma?: string, ...rest: number[]) {\n",
    "  let total = alpha;\n",
    "  total += beta;\n",
    "  return total + rest.length + (gamma ? 1 : 0);\n",
    "}\n",
);

/// Destructured parameters: object (renaming, default, rest) and array
/// (holes, nesting, rest).
const SOURCES_PATTERN_PARAMETERS: &str = concat!(
    "function pick({ alpha, beta: gamma = 1, ...rest }, [delta, [epsilon], ...tail]) {\n",
    "  return alpha + gamma + delta + epsilon + rest.length + tail.length;\n",
    "}\n",
);

/// `let`/`const`/`var` locals with reads and writes.
const SOURCES_LOCALS: &str = concat!(
    "function run() {\n",
    "  let counter = 0;\n",
    "  const step = 2;\n",
    "  var label = 'x';\n",
    "  counter = counter + step;\n",
    "  label += 'y';\n",
    "  return counter + label;\n",
    "}\n",
);

/// Nested function declarations: an inner parameter shadows the outer local,
/// a sibling function declares its own binding of the same name, and the
/// outer body keeps using the outer binding.
const SOURCES_CLOSURES: &str = concat!(
    "function outer() {\n",
    "  let value = 1;\n",
    "  function inner(value: number) {\n",
    "    return value + 10;\n",
    "  }\n",
    "  function sibling() {\n",
    "    let value = 2;\n",
    "    return value;\n",
    "  }\n",
    "  return inner(value) + sibling() + value;\n",
    "}\n",
);

/// A local that shadows a top-level exported declaration of the same name.
const SOURCES_SHADOWED_EXPORT: &str = concat!(
    "export const limit = 1;\n",
    "export function clamp(): number {\n",
    "  let limit = 2;\n",
    "  return limit;\n",
    "}\n",
    "const outside = limit;\n",
);

/// `if`/`else`, `while`, and `switch` blocks with sibling and shadowing
/// declarations.
const SOURCES_BLOCKS: &str = concat!(
    "function flow(flag: boolean) {\n",
    "  let depth = 0;\n",
    "  if (flag) {\n",
    "    let depth = 1;\n",
    "    depth = depth + 1;\n",
    "  } else {\n",
    "    let depth = 2;\n",
    "    depth = depth + 2;\n",
    "  }\n",
    "  while (flag) {\n",
    "    depth = depth + 1;\n",
    "  }\n",
    "  switch (depth) {\n",
    "    case 1: {\n",
    "      let branch = 1;\n",
    "      depth = depth + branch;\n",
    "      break;\n",
    "    }\n",
    "    default: {\n",
    "      let branch = 2;\n",
    "      depth = depth + branch;\n",
    "    }\n",
    "  }\n",
    "  return depth;\n",
    "}\n",
);

/// Loop heads: `for (let i…)`, `for (const x of …)`, `for (const k in …)`,
/// and a `while` body.
const SOURCES_LOOPS: &str = concat!(
    "function walk(items: number[]) {\n",
    "  let total = 0;\n",
    "  for (let index = 0; index < items.length; index++) {\n",
    "    total = total + index;\n",
    "  }\n",
    "  for (const item of items) {\n",
    "    total = total + item;\n",
    "  }\n",
    "  for (const key in items) {\n",
    "    total = total + key.length;\n",
    "  }\n",
    "  while (total > 0) {\n",
    "    total = total - 1;\n",
    "  }\n",
    "  return total;\n",
    "}\n",
);

/// `try`/`catch` with a shadowing local inside both handlers.
const SOURCES_CATCH: &str = concat!(
    "function guard() {\n",
    "  try {\n",
    "    let risky = 1;\n",
    "    return risky;\n",
    "  } catch (error) {\n",
    "    let risky = 2;\n",
    "    return error + risky;\n",
    "  }\n",
    "}\n",
);

/// Destructuring in local declarations.
const SOURCES_PATTERN_LOCALS: &str = concat!(
    "function split(input: number[]) {\n",
    "  let { alpha, beta: gamma = 1, ...rest } = input;\n",
    "  const [delta, [epsilon], ...tail] = input;\n",
    "  return alpha + gamma + delta + epsilon + rest.length + tail.length;\n",
    "}\n",
);

/// Arrow functions with expression and block bodies, capturing an outer
/// local; a block-local shadows a name in the enclosing body.
const SOURCES_ARROWS: &str = concat!(
    "function host() {\n",
    "  let base = 1;\n",
    "  const add = (left, right) => left + right + base;\n",
    "  const block = (seed) => {\n",
    "    let doubled = seed * 2;\n",
    "    return doubled + base;\n",
    "  };\n",
    "  const bare = item => item + base;\n",
    "  return add(base, base) + block(base) + bare(base);\n",
    "}\n",
);

/// A function expression holding a local and capturing an outer local.
const SOURCES_FUNCTION_EXPRESSIONS: &str = concat!(
    "function host() {\n",
    "  let offset = 1;\n",
    "  const pick = function (item) {\n",
    "    let chosen = item;\n",
    "    return chosen + offset;\n",
    "  };\n",
    "  const choose = function named(seed) {\n",
    "    return seed + offset;\n",
    "  };\n",
    "  return pick(offset) + choose(offset);\n",
    "}\n",
);

/// Class and struct method bodies, with an unqualified member read that keeps
/// resolving through the member fallback.
const SOURCES_METHODS: &str = concat!(
    "class Accumulator {\n",
    "  seed: number = 0;\n",
    "  add(delta: number): number {\n",
    "    let next = this.seed + delta;\n",
    "    return next;\n",
    "  }\n",
    "}\n",
    "@Component\n",
    "struct Panel {\n",
    "  build() {\n",
    "    let label = 'panel';\n",
    "    Text(label)\n",
    "  }\n",
    "}\n",
);

/// Arrows in call arguments and a curried arrow chain, capturing a body
/// local.
const SOURCES_CALL_ARROWS: &str = concat!(
    "function each(handler) {\n",
    "  return handler;\n",
    "}\n",
    "function run(items) {\n",
    "  let total = 0;\n",
    "  each((entry) => {\n",
    "    let local = entry;\n",
    "    total = total + local;\n",
    "  });\n",
    "  const curry = (first) => (second) => first + second + total;\n",
    "  return total + curry(1)(2);\n",
    "}\n",
);

/// Class members: a field arrow initializer, a getter body, sibling methods
/// declaring the same local, and a class declared inside a function body.
const SOURCES_MEMBERS: &str = concat!(
    "class Widget {\n",
    "  handler = (event) => {\n",
    "    let seen = event;\n",
    "    return seen;\n",
    "  };\n",
    "  get size(): number {\n",
    "    let computed = 1;\n",
    "    return computed;\n",
    "  }\n",
    "  one() {\n",
    "    let shared = 1;\n",
    "    return shared;\n",
    "  }\n",
    "  two() {\n",
    "    let shared = 2;\n",
    "    return shared;\n",
    "  }\n",
    "}\n",
    "function host() {\n",
    "  class Inner {\n",
    "    step(input) {\n",
    "      let doubled = input * 2;\n",
    "      return doubled;\n",
    "    }\n",
    "  }\n",
    "  let beside = 1;\n",
    "  return beside;\n",
    "}\n",
);

/// Destructuring in a module-level declaration and in a `for…of` head.
const SOURCES_PATTERN_HEADS: &str = concat!(
    "const { alpha, beta: gamma } = source;\n",
    "function walk(pairs) {\n",
    "  for (const [head, tail] of pairs) {\n",
    "    use(head, tail);\n",
    "  }\n",
    "  return gamma + alpha;\n",
    "}\n",
);

/// A method's own type parameter used in its type positions.
const SOURCES_METHOD_TYPES: &str = concat!(
    "class Gauge {\n",
    "  read<T>(value: T): T {\n",
    "    let echo: T = value;\n",
    "    return echo;\n",
    "  }\n",
    "}\n",
);

/// A generic arrow: its type parameter is the documented exclusion, its
/// value parameter still binds.
const SOURCES_GENERIC_ARROW: &str = "const identity = <T>(value: T) => value;\n";

/// An unclosed arrow body at end of file.
const SOURCES_DAMAGED_ARROW: &str = concat!(
    "const broken = (value) => {\n",
    "  let kept = value;\n",
    "  return kept;\n",
);

/// A local type alias and a function type parameter used in type positions.
const SOURCES_LOCAL_TYPES: &str = concat!(
    "function measured<T>(value: T) {\n",
    "  type Sample = number;\n",
    "  let reading: Sample = 1;\n",
    "  let echoed: T = value;\n",
    "  return reading + echoed;\n",
    "}\n",
);

/// A nested local next to its spellings in a comment, a string, and a
/// template expression.
const SOURCES_TRIVIA: &str = concat!(
    "function quiet() {\n",
    "  let token = 1;\n",
    "  // token\n",
    "  const text = 'token';\n",
    "  const templated = `token ${token}`;\n",
    "  return token + text + templated;\n",
    "}\n",
);

/// Damaged nested declarations around healthy bindings.
const SOURCES_DAMAGED: &str = concat!(
    "function broken() {\n",
    "  let kept = 1;\n",
    "  kept = kept + 1;\n",
    "  return kept;\n",
);

/// A generic `new` in a declarator initializer. Until the parser stopped
/// absorbing the rest of the scope into that one declaration, everything
/// after `cache` was swallowed by the `cache` item and lost its symbol.
///
/// Probe evidence (DevEco 26.0.0.821, `standardIndex.js`, 2026-09-19, the
/// driver in `/tmp/hapx-probe-a`): with this source the reference answers
/// `next` at `4:6-4:10` with references `[4:6-4:10, 5:9-5:13]` and `used` at
/// `5:6-5:10` with references `[5:6-5:10, 6:9-6:13]` — both are ordinary
/// locals. The same run on the pre-fix crate answered the empty set for
/// every caret of `next` and `used`, and reported a spurious TS 1005
/// `'}' expected.` at end of file.
const SOURCES_GENERIC_NEW: &str = concat!(
    "function build() {\n",
    "  let cache = new Map<string, number>();\n",
    "  let next = 1;\n",
    "  let used = next + cache.size;\n",
    "  return used;\n",
    "}\n",
);

// ---------------------------------------------------------------------------
// Success: parameters
// ---------------------------------------------------------------------------

#[test]
fn generic_new_initializers_keep_the_following_locals_bound() {
    let snapshot = snapshot_for(SOURCES_GENERIC_NEW);
    // `next` keeps its declaration and its single read after the generic
    // `new` that used to swallow it.
    let next_declaration = location(SOURCES_GENERIC_NEW, "next", 0);
    let next_expected = vec![
        range_of(SOURCES_GENERIC_NEW, "next", 0),
        range_of(SOURCES_GENERIC_NEW, "next", 1),
    ];
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_GENERIC_NEW, "next", 1)),
        Some(next_declaration)
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_GENERIC_NEW, "next", 0, true),
        next_expected
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_GENERIC_NEW, "next", 1),
        vec![
            (range_of(SOURCES_GENERIC_NEW, "next", 0), WRITE),
            (range_of(SOURCES_GENERIC_NEW, "next", 1), READ),
        ]
    );
    // `used` is declared after both; it would be unbound if the absorption
    // had happened.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_GENERIC_NEW, "used", 1, true),
        vec![
            range_of(SOURCES_GENERIC_NEW, "used", 0),
            range_of(SOURCES_GENERIC_NEW, "used", 1),
        ]
    );
    // `cache` itself keeps the declaration and the member read.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_GENERIC_NEW, "cache", 0, true),
        vec![
            range_of(SOURCES_GENERIC_NEW, "cache", 0),
            range_of(SOURCES_GENERIC_NEW, "cache", 1),
        ]
    );
}

#[test]
fn function_parameters_bind_their_declaration_and_uses() {
    let snapshot = snapshot_for(SOURCES_PARAMETERS);
    // `alpha`: the parameter declaration and its single body read.
    let declaration = location(SOURCES_PARAMETERS, "alpha", 0);
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_PARAMETERS, "alpha", 1)),
        Some(declaration.clone()),
        "a use of a parameter reaches its declaration"
    );
    // Every caret position of the binding answers the same set.
    let expected = vec![
        range_of(SOURCES_PARAMETERS, "alpha", 0),
        range_of(SOURCES_PARAMETERS, "alpha", 1),
    ];
    for occurrence in 0..2 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_PARAMETERS, "alpha", occurrence, true),
            expected,
            "caret on alpha #{occurrence}"
        );
    }
    // The declaration token itself resolves: it sits in the parameter list,
    // which is covered by the function's own scope.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_PARAMETERS, "alpha", 0)),
        Some(declaration)
    );
    // Rename from a *use* rewrites the parameter declaration and the use.
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_PARAMETERS, "beta", 1),
        vec![
            range_of(SOURCES_PARAMETERS, "beta", 0),
            range_of(SOURCES_PARAMETERS, "beta", 1),
        ]
    );
    // prepareRename at the use reports the caret's own token.
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(SOURCES_PARAMETERS, "rest", 1)),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(SOURCES_PARAMETERS, "rest", 1),
            placeholder: "rest".to_string(),
        })
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_PARAMETERS, "gamma", 1),
        vec![
            range_of(SOURCES_PARAMETERS, "gamma", 0),
            range_of(SOURCES_PARAMETERS, "gamma", 1),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_PARAMETERS, "rest", 1),
        vec![
            range_of(SOURCES_PARAMETERS, "rest", 0),
            range_of(SOURCES_PARAMETERS, "rest", 1),
        ]
    );
}

#[test]
fn destructured_parameters_bind_every_leaf_and_rename_from_a_use() {
    let snapshot = snapshot_for(SOURCES_PATTERN_PARAMETERS);
    for (needle, occurrences) in [
        ("alpha", 2),
        ("gamma", 2),
        ("rest", 2),
        ("delta", 2),
        ("epsilon", 2),
        ("tail", 2),
    ] {
        let expected: Vec<lsp_types::Range> = (0..occurrences)
            .map(|occurrence| range_of(SOURCES_PATTERN_PARAMETERS, needle, occurrence))
            .collect();
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_PATTERN_PARAMETERS,
                needle,
                occurrences - 1,
                true
            ),
            expected,
            "destructured parameter target {needle} binds its leaf and its use"
        );
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_PATTERN_PARAMETERS, needle, occurrences - 1)
            ),
            Some(location(SOURCES_PATTERN_PARAMETERS, needle, 0)),
            "the use of {needle} reaches the leaf in the parameter pattern"
        );
        assert_eq!(
            rename_ranges(
                &snapshot,
                SOURCES_PATTERN_PARAMETERS,
                needle,
                occurrences - 1
            ),
            expected,
            "renaming {needle} from its use rewrites the leaf"
        );
    }
}

// ---------------------------------------------------------------------------
// Success: locals, closures, blocks, loops, catch
// ---------------------------------------------------------------------------

#[test]
fn local_declarations_bind_reads_and_writes() {
    let snapshot = snapshot_for(SOURCES_LOCALS);
    for (needle, occurrences) in [("counter", 4), ("step", 2), ("label", 3)] {
        let expected: Vec<lsp_types::Range> = (0..occurrences)
            .map(|occurrence| range_of(SOURCES_LOCALS, needle, occurrence))
            .collect();
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_LOCALS, needle, 0, true),
            expected,
            "{needle} binds every spelling in the body"
        );
        // From the last use as well as from the declaration.
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_LOCALS, needle, occurrences - 1, true),
            expected,
            "{needle} answers the same set from a use"
        );
        assert_eq!(
            rename_ranges(&snapshot, SOURCES_LOCALS, needle, occurrences - 1),
            expected,
            "renaming {needle} from a use rewrites every occurrence"
        );
    }
    // `references` without the declaration drops exactly the declaration.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LOCALS, "counter", 0, false),
        (1..4)
            .map(|occurrence| range_of(SOURCES_LOCALS, "counter", occurrence))
            .collect::<Vec<_>>()
    );
    // The declaration and the assignment targets are writes; the reads are
    // reads.
    assert_eq!(
        highlights(&snapshot, SOURCES_LOCALS, "counter", 0),
        vec![
            (range_of(SOURCES_LOCALS, "counter", 0), WRITE),
            (range_of(SOURCES_LOCALS, "counter", 1), WRITE),
            (range_of(SOURCES_LOCALS, "counter", 2), READ),
            (range_of(SOURCES_LOCALS, "counter", 3), READ),
        ]
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_LOCALS, "label", 2),
        vec![
            (range_of(SOURCES_LOCALS, "label", 0), WRITE),
            (range_of(SOURCES_LOCALS, "label", 1), WRITE),
            (range_of(SOURCES_LOCALS, "label", 2), READ),
        ]
    );
}

#[test]
fn nested_closures_shadow_and_never_merge() {
    let snapshot = snapshot_for(SOURCES_CLOSURES);
    let outer_expected = vec![
        range_of(SOURCES_CLOSURES, "value", 0),
        range_of(SOURCES_CLOSURES, "value", 5),
        range_of(SOURCES_CLOSURES, "value", 6),
    ];
    // Caret on the outer declaration, on the argument that reads it, and on
    // the last outer read: the inner parameter and the sibling local stay
    // out.
    for occurrence in [0usize, 5, 6] {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_CLOSURES, "value", occurrence, true),
            outer_expected,
            "outer value #{occurrence}"
        );
    }
    // The inner parameter is its own binding.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLOSURES, "value", 1, true),
        vec![
            range_of(SOURCES_CLOSURES, "value", 1),
            range_of(SOURCES_CLOSURES, "value", 2),
        ],
        "the inner parameter and its body read"
    );
    // The sibling scope's local is its own binding too.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLOSURES, "value", 3, true),
        vec![
            range_of(SOURCES_CLOSURES, "value", 3),
            range_of(SOURCES_CLOSURES, "value", 4),
        ],
        "the sibling local and its body read"
    );
    // The nested function names bind in the enclosing body scope.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLOSURES, "inner", 0, true),
        vec![
            range_of(SOURCES_CLOSURES, "inner", 0),
            range_of(SOURCES_CLOSURES, "inner", 1),
        ]
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_CLOSURES, "sibling", 1)),
        Some(location(SOURCES_CLOSURES, "sibling", 0))
    );
}

#[test]
fn a_local_shadowing_a_top_level_export_does_not_merge() {
    let snapshot = snapshot_for(SOURCES_SHADOWED_EXPORT);
    // The local: its declaration and its read only.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_SHADOWED_EXPORT, "limit", 1, true),
        vec![
            range_of(SOURCES_SHADOWED_EXPORT, "limit", 1),
            range_of(SOURCES_SHADOWED_EXPORT, "limit", 2),
        ],
        "the body local stays separate from the exported declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_SHADOWED_EXPORT, "limit", 2),
        vec![
            range_of(SOURCES_SHADOWED_EXPORT, "limit", 1),
            range_of(SOURCES_SHADOWED_EXPORT, "limit", 2),
        ]
    );
    // The exported declaration: its declaration and the module-level read —
    // never the local.
    let exported = vec![
        range_of(SOURCES_SHADOWED_EXPORT, "limit", 0),
        range_of(SOURCES_SHADOWED_EXPORT, "limit", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_SHADOWED_EXPORT, "limit", 0, true),
        exported
    );
    // Reached from the module-level read too.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_SHADOWED_EXPORT, "limit", 3, true),
        exported
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_SHADOWED_EXPORT, "limit", 2),
        vec![
            (range_of(SOURCES_SHADOWED_EXPORT, "limit", 1), WRITE),
            (range_of(SOURCES_SHADOWED_EXPORT, "limit", 2), READ),
        ],
        "highlighting the local never reaches the export"
    );
}

#[test]
fn block_scopes_shadow_and_sibling_branches_stay_separate() {
    let snapshot = snapshot_for(SOURCES_BLOCKS);
    // The function-level `depth`: declaration plus the `while` and `switch`
    // head/subject reads plus the `return` — never the branch locals.
    let outer: Vec<lsp_types::Range> = [
        range_of(SOURCES_BLOCKS, "depth", 0),
        range_of(SOURCES_BLOCKS, "depth", 7),
        range_of(SOURCES_BLOCKS, "depth", 8),
        range_of(SOURCES_BLOCKS, "depth", 9),
        range_of(SOURCES_BLOCKS, "depth", 10),
        range_of(SOURCES_BLOCKS, "depth", 11),
        range_of(SOURCES_BLOCKS, "depth", 12),
        range_of(SOURCES_BLOCKS, "depth", 13),
        range_of(SOURCES_BLOCKS, "depth", 14),
    ]
    .to_vec();
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_BLOCKS, "depth", 0, true),
        outer
    );
    // The `if` branch local and the `else` branch local are two bindings,
    // each with its declaration, its assignment target, and its read.
    for occurrences in [[1usize, 2, 3], [4, 5, 6]] {
        let expected: Vec<lsp_types::Range> = occurrences
            .iter()
            .map(|occurrence| range_of(SOURCES_BLOCKS, "depth", *occurrence))
            .collect();
        for occurrence in occurrences {
            assert_eq!(
                reference_ranges(&snapshot, SOURCES_BLOCKS, "depth", occurrence, true),
                expected,
                "branch local at occurrence {occurrence}"
            );
        }
    }
    // The two `switch` case locals stay separate as well.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_BLOCKS, "branch", 0, true),
        vec![
            range_of(SOURCES_BLOCKS, "branch", 0),
            range_of(SOURCES_BLOCKS, "branch", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_BLOCKS, "branch", 2, true),
        vec![
            range_of(SOURCES_BLOCKS, "branch", 2),
            range_of(SOURCES_BLOCKS, "branch", 3),
        ]
    );
}

#[test]
fn loop_heads_bind_their_declarations() {
    let snapshot = snapshot_for(SOURCES_LOOPS);
    for (needle, occurrences) in [("total", 11), ("index", 4), ("item", 2), ("key", 2)] {
        let expected: Vec<lsp_types::Range> = (0..occurrences)
            .map(|occurrence| range_of(SOURCES_LOOPS, needle, occurrence))
            .collect();
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_LOOPS, needle, 0, true),
            expected,
            "{needle} binds its head declaration and every body use"
        );
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_LOOPS, needle, occurrences - 1)
            ),
            Some(location(SOURCES_LOOPS, needle, 0)),
            "the last use of {needle} reaches the loop head"
        );
        assert_eq!(
            rename_ranges(&snapshot, SOURCES_LOOPS, needle, occurrences - 1),
            expected
        );
    }
    // The `for` head is a write, the condition a read, the update a write.
    assert_eq!(
        highlights(&snapshot, SOURCES_LOOPS, "index", 1),
        vec![
            (range_of(SOURCES_LOOPS, "index", 0), WRITE),
            (range_of(SOURCES_LOOPS, "index", 1), READ),
            (range_of(SOURCES_LOOPS, "index", 2), WRITE),
            (range_of(SOURCES_LOOPS, "index", 3), READ),
        ]
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_LOOPS, "item", 1),
        vec![
            (range_of(SOURCES_LOOPS, "item", 0), WRITE),
            (range_of(SOURCES_LOOPS, "item", 1), READ),
        ]
    );
}

#[test]
fn catch_bindings_bind_and_do_not_merge_with_the_try_block() {
    let snapshot = snapshot_for(SOURCES_CATCH);
    // The `try` block local and the `catch` block local are distinct.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CATCH, "risky", 0, true),
        vec![
            range_of(SOURCES_CATCH, "risky", 0),
            range_of(SOURCES_CATCH, "risky", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CATCH, "risky", 2, true),
        vec![
            range_of(SOURCES_CATCH, "risky", 2),
            range_of(SOURCES_CATCH, "risky", 3),
        ]
    );
    // The catch parameter binds in its clause.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_CATCH, "error", 1)),
        Some(location(SOURCES_CATCH, "error", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CATCH, "error", 0, true),
        vec![
            range_of(SOURCES_CATCH, "error", 0),
            range_of(SOURCES_CATCH, "error", 1),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_CATCH, "error", 1),
        vec![
            range_of(SOURCES_CATCH, "error", 0),
            range_of(SOURCES_CATCH, "error", 1),
        ]
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_CATCH, "error", 1),
        vec![
            (range_of(SOURCES_CATCH, "error", 0), WRITE),
            (range_of(SOURCES_CATCH, "error", 1), READ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Success: destructuring, arrows, function expressions, methods, types
// ---------------------------------------------------------------------------

#[test]
fn destructured_local_declarations_bind_every_leaf() {
    let snapshot = snapshot_for(SOURCES_PATTERN_LOCALS);
    for (needle, occurrences) in [
        ("alpha", 2),
        ("gamma", 2),
        ("rest", 2),
        ("delta", 2),
        ("epsilon", 2),
        ("tail", 2),
    ] {
        let expected: Vec<lsp_types::Range> = (0..occurrences)
            .map(|occurrence| range_of(SOURCES_PATTERN_LOCALS, needle, occurrence))
            .collect();
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_PATTERN_LOCALS,
                needle,
                occurrences - 1,
                true
            ),
            expected,
            "destructured local {needle} binds its leaf and its use"
        );
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_PATTERN_LOCALS, needle, occurrences - 1)
            ),
            Some(location(SOURCES_PATTERN_LOCALS, needle, 0)),
            "the use of {needle} reaches its leaf"
        );
        assert_eq!(
            rename_ranges(&snapshot, SOURCES_PATTERN_LOCALS, needle, occurrences - 1),
            expected
        );
    }
    // The destructured leaves are writes at their declaration.
    assert_eq!(
        highlights(&snapshot, SOURCES_PATTERN_LOCALS, "alpha", 1),
        vec![
            (range_of(SOURCES_PATTERN_LOCALS, "alpha", 0), WRITE),
            (range_of(SOURCES_PATTERN_LOCALS, "alpha", 1), READ),
        ]
    );
}

#[test]
fn arrow_functions_bind_parameters_bodies_and_captures() {
    let snapshot = snapshot_for(SOURCES_ARROWS);
    // The arrow parameter binds its declaration and its body use.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_ARROWS, "left", 1)),
        Some(location(SOURCES_ARROWS, "left", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_ARROWS, "left", 1, true),
        vec![
            range_of(SOURCES_ARROWS, "left", 0),
            range_of(SOURCES_ARROWS, "left", 1),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_ARROWS, "left", 1),
        vec![
            range_of(SOURCES_ARROWS, "left", 0),
            range_of(SOURCES_ARROWS, "left", 1),
        ]
    );
    // The single-parameter arrow without parens binds too.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_ARROWS, "item", 1)),
        Some(location(SOURCES_ARROWS, "item", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_ARROWS, "item", 0, true),
        vec![
            range_of(SOURCES_ARROWS, "item", 0),
            range_of(SOURCES_ARROWS, "item", 1),
        ]
    );
    // The arrow body's own local binds, and the enclosing local is captured
    // by every arrow.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_ARROWS, "doubled", 0, true),
        vec![
            range_of(SOURCES_ARROWS, "doubled", 0),
            range_of(SOURCES_ARROWS, "doubled", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_ARROWS, "base", 0, true),
        (0..8)
            .map(|occurrence| range_of(SOURCES_ARROWS, "base", occurrence))
            .collect::<Vec<_>>(),
        "the captured local binds through every arrow body"
    );
}

#[test]
fn function_expressions_bind_parameters_and_bodies() {
    let snapshot = snapshot_for(SOURCES_FUNCTION_EXPRESSIONS);
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_FUNCTION_EXPRESSIONS, "item", 1)
        ),
        Some(location(SOURCES_FUNCTION_EXPRESSIONS, "item", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_FUNCTION_EXPRESSIONS, "item", 0, true),
        vec![
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "item", 0),
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "item", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_FUNCTION_EXPRESSIONS, "chosen", 0, true),
        vec![
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "chosen", 0),
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "chosen", 1),
        ]
    );
    // A named function expression still binds its parameters and body.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_FUNCTION_EXPRESSIONS, "seed", 0, true),
        vec![
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "seed", 0),
            range_of(SOURCES_FUNCTION_EXPRESSIONS, "seed", 1),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_FUNCTION_EXPRESSIONS, "offset", 2),
        (0..5)
            .map(|occurrence| range_of(SOURCES_FUNCTION_EXPRESSIONS, "offset", occurrence))
            .collect::<Vec<_>>(),
        "the captured local binds through both function expressions"
    );
}

#[test]
fn class_and_struct_method_bodies_bind_parameters_and_locals() {
    let snapshot = snapshot_for(SOURCES_METHODS);
    // A method parameter binds in the method body.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_METHODS, "delta", 1)),
        Some(location(SOURCES_METHODS, "delta", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_METHODS, "delta", 0, true),
        vec![
            range_of(SOURCES_METHODS, "delta", 0),
            range_of(SOURCES_METHODS, "delta", 1),
        ]
    );
    // A method body local binds.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_METHODS, "next", 0, true),
        vec![
            range_of(SOURCES_METHODS, "next", 0),
            range_of(SOURCES_METHODS, "next", 1),
        ]
    );
    // For the struct method too.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_METHODS, "label", 1, true),
        vec![
            range_of(SOURCES_METHODS, "label", 0),
            range_of(SOURCES_METHODS, "label", 1),
        ]
    );
    // The unqualified member read keeps resolving through the member
    // fallback (the pre-existing member contract).
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_METHODS, "seed", 1, true),
        vec![
            range_of(SOURCES_METHODS, "seed", 0),
            range_of(SOURCES_METHODS, "seed", 1),
        ],
        "an unqualified member read still binds the field declaration"
    );
}

#[test]
fn local_type_aliases_and_function_type_parameters_bind_type_positions() {
    let snapshot = snapshot_for(SOURCES_LOCAL_TYPES);
    // The body-local type alias: its declaration and the annotation use.
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_LOCAL_TYPES, "Sample", 1)
        ),
        Some(location(SOURCES_LOCAL_TYPES, "Sample", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LOCAL_TYPES, "Sample", 1, true),
        vec![
            range_of(SOURCES_LOCAL_TYPES, "Sample", 0),
            range_of(SOURCES_LOCAL_TYPES, "Sample", 1),
        ]
    );
    // The function's own type parameter: the declaration in `<T>` and both
    // type-position uses (the parameter annotation, the local annotation).
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LOCAL_TYPES, "T", 1, true),
        vec![
            range_of(SOURCES_LOCAL_TYPES, "T", 0),
            range_of(SOURCES_LOCAL_TYPES, "T", 1),
            range_of(SOURCES_LOCAL_TYPES, "T", 2),
        ]
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_LOCAL_TYPES, "T", 2)),
        Some(location(SOURCES_LOCAL_TYPES, "T", 0))
    );
}

// ---------------------------------------------------------------------------
// Boundary: trivia, UTF-16, position handling
// ---------------------------------------------------------------------------

#[test]
fn nested_bindings_ignore_comments_strings_and_template_contents() {
    let snapshot = snapshot_for(SOURCES_TRIVIA);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TRIVIA, "token", 4, true),
        vec![
            range_of(SOURCES_TRIVIA, "token", 0),
            range_of(SOURCES_TRIVIA, "token", 4),
            range_of(SOURCES_TRIVIA, "token", 5),
        ],
        "the comment, the string, and the template head stay out; the \
         interpolated expression is a real read"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_TRIVIA, "token", 4),
        vec![
            (range_of(SOURCES_TRIVIA, "token", 0), WRITE),
            (range_of(SOURCES_TRIVIA, "token", 4), READ),
            (range_of(SOURCES_TRIVIA, "token", 5), READ),
        ]
    );
    // The comment spelling is not an identifier: no caret resolves there.
    for trivia in [1usize, 2, 3] {
        let position = position_of(SOURCES_TRIVIA, "token", trivia);
        assert_eq!(
            definition(&snapshot, URI, position),
            None,
            "trivia #{trivia}"
        );
        assert!(
            document_highlight(&snapshot, URI, position).is_empty(),
            "trivia #{trivia}"
        );
    }
}

#[test]
fn nested_scope_ranges_are_utf16_after_a_non_bmp_character() {
    let source = "const face = '\u{1F600}';\nfunction sized() {\n  let width = 1;\n  width = width + 1;\n  return width;\n}\n";
    let snapshot = snapshot_for(source);
    assert_eq!(
        reference_ranges(&snapshot, source, "width", 0, true),
        vec![
            range_of(source, "width", 0),
            range_of(source, "width", 1),
            range_of(source, "width", 2),
            range_of(source, "width", 3),
        ]
    );
    // The emoji sits on line 0; the nested binding on later lines must still
    // report UTF-16 columns of its own line.
    let ranges = reference_ranges(&snapshot, source, "width", 3, true);
    assert_eq!(ranges[0].start.character, 6);
    assert_eq!(ranges[0].start.line, 2);
}

#[test]
fn caret_on_a_parameter_declaration_binds_the_parameter() {
    let snapshot = snapshot_for(SOURCES_PARAMETERS);
    // The parameter list sits outside the body scope; the declaration token
    // must still bind to the parameter, not to the function or nothing.
    assert_eq!(
        highlights(&snapshot, SOURCES_PARAMETERS, "total", 0).len(),
        3,
        "the caret on the local declaration lists every occurrence"
    );
    let expected = vec![
        range_of(SOURCES_PARAMETERS, "beta", 0),
        range_of(SOURCES_PARAMETERS, "beta", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_PARAMETERS, "beta", 0, true),
        expected
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_PARAMETERS, "beta", 0, false),
        vec![range_of(SOURCES_PARAMETERS, "beta", 1)],
        "the declaration occurrence is dropped on request"
    );
}

// ---------------------------------------------------------------------------
// Failure: unresolved positions stay silent
// ---------------------------------------------------------------------------

#[test]
fn unresolved_nested_names_answer_nothing() {
    let source = "function quiet() {\n  let known = 1;\n  return known + mystery(unknown);\n}\n";
    let snapshot = snapshot_for(source);
    for needle in ["mystery", "unknown"] {
        let position = position_of(source, needle, 0);
        assert_eq!(definition(&snapshot, URI, position), None, "{needle}");
        assert!(
            references(&snapshot, URI, position, true).is_empty(),
            "{needle}"
        );
        assert!(
            rename(&snapshot, URI, position, "renamed")
                .expect("valid name")
                .is_none(),
            "{needle} is not renamable"
        );
        assert!(
            document_highlight(&snapshot, URI, position).is_empty(),
            "{needle}"
        );
        assert_eq!(prepare_rename(&snapshot, URI, position), None, "{needle}");
    }
    // The known binding keeps working in the same body.
    assert_eq!(
        reference_ranges(&snapshot, source, "known", 1, true),
        vec![range_of(source, "known", 0), range_of(source, "known", 1)]
    );
}

#[test]
fn positions_that_cannot_bind_are_rejected_or_ignored() {
    let source = "function quiet() {\n  let known = 1;\n  // known\n  return known;\n}\n";
    let snapshot = snapshot_for(source);
    // A reserved word is a protocol error for rename and null for the other
    // features.
    let keyword = position_of(source, "let", 0);
    assert_eq!(
        rename(&snapshot, URI, keyword, "renamed"),
        Err(RenameError::Invalid(InvalidRename(
            "cannot rename the reserved word 'let'".to_string()
        )))
    );
    assert_eq!(definition(&snapshot, URI, keyword), None);
    assert!(document_highlight(&snapshot, URI, keyword).is_empty());
    // The comment spelling is not an identifier at all.
    let comment = position_at(source, offset_of(source, "known", 1));
    assert_eq!(definition(&snapshot, URI, comment), None);
    assert!(
        rename(&snapshot, URI, comment, "renamed")
            .expect("valid name")
            .is_none()
    );
    // An invalid new name is rejected before any resolution.
    assert!(matches!(
        rename(&snapshot, URI, position_of(source, "known", 0), "1bad"),
        Err(RenameError::Invalid(InvalidRename(_)))
    ));
}

#[test]
fn arrows_in_call_arguments_and_curried_chains_bind() {
    let snapshot = snapshot_for(SOURCES_CALL_ARROWS);
    // A call-argument arrow's parameter and body local bind.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_CALL_ARROWS, "entry", 1)),
        Some(location(SOURCES_CALL_ARROWS, "entry", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CALL_ARROWS, "entry", 1, true),
        vec![
            range_of(SOURCES_CALL_ARROWS, "entry", 0),
            range_of(SOURCES_CALL_ARROWS, "entry", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CALL_ARROWS, "local", 1, true),
        vec![
            range_of(SOURCES_CALL_ARROWS, "local", 0),
            range_of(SOURCES_CALL_ARROWS, "local", 1),
        ]
    );
    // A curried chain keeps each arrow's own parameter, and the innermost
    // body still captures the enclosing function's local.
    for (needle, occurrence) in [("first", 1usize), ("second", 1)] {
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_CALL_ARROWS, needle, occurrence)
            ),
            Some(location(SOURCES_CALL_ARROWS, needle, 0)),
            "{needle}"
        );
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_CALL_ARROWS, needle, occurrence, true),
            vec![
                range_of(SOURCES_CALL_ARROWS, needle, 0),
                range_of(SOURCES_CALL_ARROWS, needle, 1),
            ],
            "{needle}"
        );
    }
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CALL_ARROWS, "total", 0, true),
        (0..5)
            .map(|occurrence| range_of(SOURCES_CALL_ARROWS, "total", occurrence))
            .collect::<Vec<_>>(),
        "the captured local binds through both arrow bodies"
    );
}

#[test]
fn class_members_bind_field_arrows_accessors_and_sibling_methods() {
    let snapshot = snapshot_for(SOURCES_MEMBERS);
    // A field initializer's arrow binds its parameter and body local.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "event", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "event", 0),
            range_of(SOURCES_MEMBERS, "event", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "seen", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "seen", 0),
            range_of(SOURCES_MEMBERS, "seen", 1),
        ]
    );
    // A getter body binds its own local.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "computed", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "computed", 0),
            range_of(SOURCES_MEMBERS, "computed", 1),
        ]
    );
    // Two methods declaring the same local stay separate.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "shared", 0, true),
        vec![
            range_of(SOURCES_MEMBERS, "shared", 0),
            range_of(SOURCES_MEMBERS, "shared", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "shared", 2, true),
        vec![
            range_of(SOURCES_MEMBERS, "shared", 2),
            range_of(SOURCES_MEMBERS, "shared", 3),
        ]
    );
    // A class declared inside a function body nests its method scopes there,
    // and the function's own local stays separate.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "input", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "input", 0),
            range_of(SOURCES_MEMBERS, "input", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "doubled", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "doubled", 0),
            range_of(SOURCES_MEMBERS, "doubled", 1),
        ]
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_MEMBERS, "beside", 1, true),
        vec![
            range_of(SOURCES_MEMBERS, "beside", 0),
            range_of(SOURCES_MEMBERS, "beside", 1),
        ]
    );
}

#[test]
fn the_outline_includes_body_locals_and_pattern_leaves() {
    // The document outline projects every binder scope. A module-level
    // destructuring declaration and the destructured loop head both contribute
    // their leaf bindings under the declaration that owns them.
    let snapshot = snapshot_for(SOURCES_PATTERN_HEADS);
    let symbols = arkts_lsp::features::document_symbol::document_symbols(&snapshot, URI)
        .expect("the open document has an outline");
    assert_eq!(
        symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.detail.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("alpha", Some("variable")),
            ("gamma", Some("variable")),
            ("walk", Some("function")),
        ],
        "the module pattern leaves and their owning function are top-level"
    );
    assert_eq!(
        symbols[2]
            .children
            .as_ref()
            .expect("body locals are nested under the function")
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["head", "tail"],
        "the loop-head bindings stay nested in the function that owns them"
    );
}

#[test]
fn merged_var_declarations_keep_their_own_outline_selection() {
    // F6 makes a later `var` adopt the identity (name range) of the first
    // same-named declaration, so the two module-level `var m2`s are one
    // variable. Each outline entry still has to select *its own* token: an
    // LSP `selectionRange` outside the entry's `range` is invalid, and the
    // second entry would otherwise send the editor to the first declaration.
    let source = concat!("var m2 = 1;\n", "var m2 = 2;\n", "let r2 = m2;\n");
    let snapshot = snapshot_for(source);
    let symbols = arkts_lsp::features::document_symbol::document_symbols(&snapshot, URI)
        .expect("the open document has an outline");
    let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
    assert_eq!(names, ["m2", "m2", "r2"]);
    let first = range_of(source, "m2", 0);
    let second = range_of(source, "m2", 1);
    let r2 = range_of(source, "r2", 0);
    assert_eq!(
        symbols[0].selection_range, first,
        "the first declaration selects itself"
    );
    assert_eq!(
        symbols[1].selection_range, second,
        "the merged second declaration selects its own token, not the first"
    );
    assert_eq!(symbols[2].selection_range, r2);
    // Every entry satisfies the LSP containment rule (`selectionRange` inside
    // `range`); before the fix the second entry's selection was the first
    // declaration's token, outside its own range.
    for symbol in &symbols {
        let outer = (symbol.range.start.line, symbol.range.start.character);
        let inner = (
            symbol.selection_range.start.line,
            symbol.selection_range.start.character,
        );
        let outer_end = (symbol.range.end.line, symbol.range.end.character);
        let inner_end = (
            symbol.selection_range.end.line,
            symbol.selection_range.end.character,
        );
        assert!(
            outer <= inner && inner_end <= outer_end,
            "{}: selection {:?} outside range {:?}",
            symbol.name,
            symbol.selection_range,
            symbol.range
        );
    }
}

#[test]
fn module_level_and_loop_head_destructuring_bind() {
    let snapshot = snapshot_for(SOURCES_PATTERN_HEADS);
    for needle in ["alpha", "gamma", "head", "tail"] {
        // Occurrence 0 is the leaf in the pattern, occurrence 1 its use: the
        // caret on either answers the same two-occurrence set, and the use
        // reaches the leaf.
        let expected = vec![
            range_of(SOURCES_PATTERN_HEADS, needle, 0),
            range_of(SOURCES_PATTERN_HEADS, needle, 1),
        ];
        for occurrence in [0usize, 1] {
            assert_eq!(
                reference_ranges(&snapshot, SOURCES_PATTERN_HEADS, needle, occurrence, true),
                expected,
                "{needle} from occurrence {occurrence}"
            );
        }
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_PATTERN_HEADS, needle, 1)
            ),
            Some(location(SOURCES_PATTERN_HEADS, needle, 0)),
            "{needle}"
        );
    }
}

#[test]
fn a_method_local_shadowing_a_field_stays_out_of_the_field_references() {
    let source = concat!(
        "class Counter {\n",
        "  count: number = 0;\n",
        "  read(): number {\n",
        "    let count = 5;\n",
        "    return count;\n",
        "  }\n",
        "  bump(): number {\n",
        "    return this.count + 1;\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(source);
    // The method-local `count`: its declaration and its read only.
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 1, true),
        vec![range_of(source, "count", 1), range_of(source, "count", 2),],
        "the local never captures the field's member access"
    );
    // The field: its declaration plus the `this.count` access in the other
    // method (the member fallback keeps working), never the local.
    assert_eq!(
        reference_ranges(&snapshot, source, "count", 0, true),
        vec![range_of(source, "count", 0), range_of(source, "count", 3),]
    );
}

#[test]
fn method_type_parameters_bind_in_the_method_scope() {
    let snapshot = snapshot_for(SOURCES_METHOD_TYPES);
    let expected: Vec<lsp_types::Range> = (0..4)
        .map(|occurrence| range_of(SOURCES_METHOD_TYPES, "T", occurrence))
        .collect();
    for occurrence in 0..4 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_METHOD_TYPES, "T", occurrence, true),
            expected,
            "type parameter occurrence {occurrence}"
        );
    }
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_METHOD_TYPES, "echo", 1, true),
        vec![
            range_of(SOURCES_METHOD_TYPES, "echo", 0),
            range_of(SOURCES_METHOD_TYPES, "echo", 1),
        ]
    );
}

/// Explicit, tested exclusion: an arrow function's own type parameter is not
/// bound. The declaration grammar records type parameters on the signature
/// (`function f<T>` and methods bind, see
/// [`method_type_parameters_bind_in_the_method_scope`]), but the arrow
/// type-parameter production is a balanced token skip that records none, so
/// `<T>` in `const f = <T>(value: T) => value` stays unresolved. The arrow's
/// *value* parameter and body still bind.
#[test]
fn generic_arrow_type_parameters_are_an_explicit_exclusion() {
    let snapshot = snapshot_for(SOURCES_GENERIC_ARROW);
    for occurrence in 0..2 {
        let position = position_of(SOURCES_GENERIC_ARROW, "T", occurrence);
        assert_eq!(
            definition(&snapshot, URI, position),
            None,
            "an unmodelled arrow type parameter never guesses a declaration"
        );
        assert!(
            references(&snapshot, URI, position, true).is_empty(),
            "an unmodelled arrow type parameter has no references"
        );
    }
    // The value parameter of the same arrow binds.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_GENERIC_ARROW, "value", 1, true),
        vec![
            range_of(SOURCES_GENERIC_ARROW, "value", 0),
            range_of(SOURCES_GENERIC_ARROW, "value", 1),
        ]
    );
}

// ---------------------------------------------------------------------------
// Preservation: cross-file bindings and imports
// ---------------------------------------------------------------------------

/// A two-file project: `lib.ets` exports `helper`, `main.ets` imports it and
/// declares a function-local `helper` that shadows the import.
fn shadowed_import_snapshot() -> (tempfile::TempDir, AnalysisSnapshot, String, String) {
    use std::collections::BTreeMap;

    use arkts_lsp::project::model::ModuleModel;
    use arkts_lsp::text::{LanguageKind, path_to_uri};

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.clone(),
            source_root: root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "nested-scope-cross-file".to_string(),
    });
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    let mut open = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
        host.open(Document::from_path(uri.clone(), &path, 1, text.to_string()));
        uri
    };
    let lib = open(
        "lib.ets",
        "export function helper(): number {\n  return 1;\n}\n",
    );
    let main = open(
        "main.ets",
        concat!(
            "import { helper } from './lib';\n",
            "function local() {\n",
            "  let helper = 2;\n",
            "  return helper;\n",
            "}\n",
            "const outside = helper();\n",
        ),
    );
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "both fixture files are check targets: {:?}",
        host.input_completeness()
    );
    (temp, host.snapshot(), main, lib)
}

#[test]
fn a_local_shadowing_an_import_keeps_the_cross_file_binding() {
    let main_source = concat!(
        "import { helper } from './lib';\n",
        "function local() {\n",
        "  let helper = 2;\n",
        "  return helper;\n",
        "}\n",
        "const outside = helper();\n",
    );
    let lib_source = "export function helper(): number {\n  return 1;\n}\n";
    let (_temp, snapshot, main, lib) = shadowed_import_snapshot();
    let at =
        |source: &str, needle: &str, occurrence: usize| position_of(source, needle, occurrence);
    let main_uri: lsp_types::Uri = main.parse().expect("valid URI");
    let lib_uri: lsp_types::Uri = lib.parse().expect("valid URI");
    // The local declaration and its use: this file only, never the import.
    let local_declaration = lsp_types::Location {
        uri: main_uri.clone(),
        range: range_of(main_source, "helper", 1),
    };
    let local_use = lsp_types::Location {
        uri: main_uri.clone(),
        range: range_of(main_source, "helper", 2),
    };
    for occurrence in [1usize, 2] {
        assert_eq!(
            references(
                &snapshot,
                main.as_str(),
                at(main_source, "helper", occurrence),
                true
            ),
            vec![local_declaration.clone(), local_use.clone()],
            "the local binding keeps its own occurrence set"
        );
    }
    // The import binding still reaches the remote declaration and only the
    // uses the local does not shadow.
    assert_eq!(
        references(&snapshot, main.as_str(), at(main_source, "helper", 0), true),
        vec![
            lsp_types::Location {
                uri: lib_uri.clone(),
                range: range_of(lib_source, "helper", 0),
            },
            lsp_types::Location {
                uri: main_uri.clone(),
                range: range_of(main_source, "helper", 0),
            },
            lsp_types::Location {
                uri: main_uri.clone(),
                range: range_of(main_source, "helper", 3),
            },
        ]
    );
    assert_eq!(
        definition(&snapshot, main.as_str(), at(main_source, "helper", 3)),
        Some(lsp_types::Location {
            uri: lib_uri,
            range: range_of(lib_source, "helper", 0),
        }),
        "a use outside the shadowing scope still crosses into the library"
    );
    assert_eq!(
        definition(&snapshot, main.as_str(), at(main_source, "helper", 2)),
        Some(local_declaration),
        "a use inside the shadowing scope stays in file"
    );
    // Renaming the local rewrites its own two occurrences only.
    let edit = rename(
        &snapshot,
        main.as_str(),
        at(main_source, "helper", 2),
        "renamed",
    )
    .expect("valid new name")
    .expect("renamable local");
    let changes: Vec<(String, lsp_types::Range)> = edit
        .changes
        .expect("changes are keyed per document")
        .iter()
        .flat_map(|(uri, edits)| {
            edits
                .iter()
                .map(move |edit| (uri.as_str().to_string(), edit.range))
        })
        .collect();
    assert_eq!(
        changes,
        vec![
            (main.clone(), range_of(main_source, "helper", 1)),
            (main.clone(), range_of(main_source, "helper", 2)),
        ]
    );
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

#[test]
fn damaged_bodies_keep_the_healthy_bindings() {
    let snapshot = snapshot_for(SOURCES_DAMAGED);
    // The unclosed function body still binds its parameter-less scope and its
    // local declaration.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DAMAGED, "kept", 0, true),
        (0..4)
            .map(|occurrence| range_of(SOURCES_DAMAGED, "kept", occurrence))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_DAMAGED, "kept", 3)),
        Some(location(SOURCES_DAMAGED, "kept", 0))
    );
}

#[test]
fn unclosed_arrow_bodies_keep_the_healthy_bindings() {
    let snapshot = snapshot_for(SOURCES_DAMAGED_ARROW);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DAMAGED_ARROW, "value", 1, true),
        vec![
            range_of(SOURCES_DAMAGED_ARROW, "value", 0),
            range_of(SOURCES_DAMAGED_ARROW, "value", 1),
        ],
        "the unclosed arrow keeps its parameter scope"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DAMAGED_ARROW, "kept", 1, true),
        vec![
            range_of(SOURCES_DAMAGED_ARROW, "kept", 0),
            range_of(SOURCES_DAMAGED_ARROW, "kept", 1),
        ]
    );
}

#[test]
fn repeated_nested_queries_are_identical() {
    let snapshot = snapshot_for(SOURCES_CLOSURES);
    let first = reference_ranges(&snapshot, SOURCES_CLOSURES, "value", 1, true);
    for _ in 0..3 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_CLOSURES, "value", 1, true),
            first
        );
    }
}

// ---------------------------------------------------------------------------
// Signature region: parameter defaults and annotations (F1)
//
// The signature region — the type parameter list, the parameter list, and the
// return type annotation — is lexically *outside* the body: a default value or
// a type annotation there resolves the signature's own bindings and the
// enclosing scopes, never a declaration of the body it precedes. Probed
// against DevEco `26.0.0.821` (`standardIndex.js`, 2026-09-19,
// `/tmp/hapx-probe-d/scenarios.json` scenarios B1-B5, B9-B12):
//
// ```text
// const x = 1; function f(y = x) { let x = 2; return y + x; }
//   `x` in `y = x` -> refs=[0:6, 1:15]      (module const, not the body let)
// function f<T>(x: T): T {}      -> refs=[0:11, 0:17, 0:21]
// type R = number; function f(): R { type R = string; }
//   return-type `R` -> refs=[0:5, 1:14]; local `type R` -> refs=[2:7]
// function f(a: number, b = a) {} -> `a` in `b = a` -> refs=[0:11, 0:26]
// const x = 1; function f(a = x, x = 1) {}
//   `x` in `a = x` -> refs=[1:15, 1:18, 2:13]  (the LATER parameter)
//   module `x`     -> refs=[0:6]               (its only spelling)
// ```

/// A parameter default next to a same-named body local.
const SOURCES_DEFAULT_VS_BODY: &str = concat!(
    "const x = 1;\n",
    "function f(y = x) {\n",
    "  let x = 2;\n",
    "  return y + x;\n",
    "}\n",
);

/// A parameter's own type annotation next to a body-local type alias.
const SOURCES_SIGNATURE_TYPE_VS_BODY: &str = concat!(
    "type Q = number;\n",
    "function f(x: Q) {\n",
    "  type Q = string;\n",
    "  return x;\n",
    "}\n",
);

/// A return type annotation next to a body-local type alias, plus the same
/// type parameter in parameter, return, and body positions.
const SOURCES_RETURN_TYPE_VS_BODY: &str = concat!(
    "type R = number;\n",
    "function f<T>(value: T): R {\n",
    "  type R = string;\n",
    "  let local: R;\n",
    "  return value;\n",
    "}\n",
);

/// Generic bounds and defaults: `C` is referenced by the type parameter list
/// only, so every spelling resolves the enclosing alias.
const SOURCES_TYPE_PARAM_BOUNDS: &str = concat!(
    "type C = number;\n",
    "function f<T extends C = C>(value: T) {\n",
    "  return value;\n",
    "}\n",
);

/// A default value that legitimately uses an earlier parameter.
const SOURCES_EARLIER_PARAM_DEFAULT: &str =
    concat!("function f(a: number, b = a) {\n", "  return b;\n", "}\n",);

/// A default value that names a *later* parameter: the parameter environment
/// holds every parameter, so the later `x` shadows the module `const x`.
const SOURCES_LATER_PARAM_SHADOW: &str = concat!(
    "const x = 1;\n",
    "function f(a = x, x = 1) {\n",
    "  return a + x;\n",
    "}\n",
);

/// A computed key inside a destructured parameter is a value use of the
/// enclosing scope, not a binding of the pattern.
const SOURCES_COMPUTED_PATTERN_PARAM: &str = concat!(
    "const key = 1;\n",
    "function f({ [key]: value } = {}) {\n",
    "  return value + key;\n",
    "}\n",
);

/// The same default-vs-body split with the body left unclosed.
const SOURCES_DAMAGED_SIGNATURE: &str = concat!(
    "const x = 1;\n",
    "function f(y = x) {\n",
    "  let x = 2;\n",
    "  return y + x;\n",
);

#[test]
fn parameter_defaults_do_not_see_body_declarations() {
    let snapshot = snapshot_for(SOURCES_DEFAULT_VS_BODY);
    // The module `const x` keeps the default as its only use; the body `let x`
    // keeps its declaration and the body read.
    let module_set = vec![
        range_of(SOURCES_DEFAULT_VS_BODY, "x", 0),
        range_of(SOURCES_DEFAULT_VS_BODY, "x", 1),
    ];
    let body_set = vec![
        range_of(SOURCES_DEFAULT_VS_BODY, "x", 2),
        range_of(SOURCES_DEFAULT_VS_BODY, "x", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 0, true),
        module_set,
        "from the module declaration"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 1, true),
        module_set,
        "a default value must not bind the body's later declaration"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 2, true),
        body_set,
        "from the body declaration"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 3, true),
        body_set,
        "from the body read"
    );
    // Definition, highlight, and rename follow the same binding.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_DEFAULT_VS_BODY, "x", 1)),
        Some(location(SOURCES_DEFAULT_VS_BODY, "x", 0)),
        "the default's definition is the module const"
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_DEFAULT_VS_BODY, "x", 3)),
        Some(location(SOURCES_DEFAULT_VS_BODY, "x", 2)),
        "a body read still reaches the body declaration"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 1),
        vec![
            (range_of(SOURCES_DEFAULT_VS_BODY, "x", 0), WRITE),
            (range_of(SOURCES_DEFAULT_VS_BODY, "x", 1), READ),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 1),
        module_set,
        "renaming from the default rewrites the module const and the default"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_DEFAULT_VS_BODY, "x", 2),
        body_set,
        "renaming from the body declaration stays in the body"
    );
}

#[test]
fn signature_type_annotations_do_not_see_body_local_types() {
    let snapshot = snapshot_for(SOURCES_SIGNATURE_TYPE_VS_BODY);
    let module_set = vec![
        range_of(SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 0),
        range_of(SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 1),
    ];
    // The parameter annotation binds the enclosing alias; the body's own
    // `type Q` is its own single-spelling symbol.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 1, true),
        module_set
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 1)
        ),
        Some(location(SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 2, true),
        vec![range_of(SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 2)],
        "the body-local alias keeps its own declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_SIGNATURE_TYPE_VS_BODY, "Q", 1),
        module_set
    );
}

/// A return type annotation naming the function's own type parameter.
const SOURCES_RETURN_TYPE_PARAM: &str =
    concat!("function g<T>(item: T): T {\n", "  return item;\n", "}\n",);

#[test]
fn return_type_annotations_resolve_the_signature_not_the_body() {
    let snapshot = snapshot_for(SOURCES_RETURN_TYPE_VS_BODY);
    // The return type `R` is in the signature region: the module alias, never
    // the body-local one.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_RETURN_TYPE_VS_BODY, "R", 1, true),
        vec![
            range_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 0),
            range_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 1),
        ]
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 1)
        ),
        Some(location(SOURCES_RETURN_TYPE_VS_BODY, "R", 0))
    );
    // The body annotation `local: R` binds the body-local alias, as does its
    // declaration.
    let local_set = vec![
        range_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 2),
        range_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_RETURN_TYPE_VS_BODY, "R", 2, true),
        local_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_RETURN_TYPE_VS_BODY, "R", 3, true),
        local_set
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_RETURN_TYPE_VS_BODY, "R", 3)
        ),
        Some(location(SOURCES_RETURN_TYPE_VS_BODY, "R", 2))
    );
    // The type parameter `T` covers its declaration and the parameter
    // annotation.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_RETURN_TYPE_VS_BODY, "T", 0, true),
        vec![
            range_of(SOURCES_RETURN_TYPE_VS_BODY, "T", 0),
            range_of(SOURCES_RETURN_TYPE_VS_BODY, "T", 1),
        ]
    );

    // A return type written with the function's own type parameter resolves
    // that parameter from every caret.
    let snapshot = snapshot_for(SOURCES_RETURN_TYPE_PARAM);
    let expected: Vec<lsp_types::Range> = (0..3)
        .map(|occurrence| range_of(SOURCES_RETURN_TYPE_PARAM, "T", occurrence))
        .collect();
    for occurrence in 0..3 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_RETURN_TYPE_PARAM, "T", occurrence, true),
            expected,
            "the return type is in the signature region (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_RETURN_TYPE_PARAM, "T", 2)
        ),
        Some(location(SOURCES_RETURN_TYPE_PARAM, "T", 0))
    );
}

#[test]
fn generic_bounds_and_defaults_resolve_the_enclosing_scope() {
    let snapshot = snapshot_for(SOURCES_TYPE_PARAM_BOUNDS);
    let expected: Vec<lsp_types::Range> = (0..3)
        .map(|occurrence| range_of(SOURCES_TYPE_PARAM_BOUNDS, "C", occurrence))
        .collect();
    for occurrence in 0..3 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_TYPE_PARAM_BOUNDS, "C", occurrence, true),
            expected,
            "the bound and the default are occurrences of the enclosing alias (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_PARAM_BOUNDS, "C", 1)
        ),
        Some(location(SOURCES_TYPE_PARAM_BOUNDS, "C", 0))
    );
}

#[test]
fn parameter_defaults_see_the_parameters_of_their_own_signature() {
    let snapshot = snapshot_for(SOURCES_EARLIER_PARAM_DEFAULT);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_EARLIER_PARAM_DEFAULT, "a", 1, true),
        vec![
            range_of(SOURCES_EARLIER_PARAM_DEFAULT, "a", 0),
            range_of(SOURCES_EARLIER_PARAM_DEFAULT, "a", 1),
        ],
        "a default may read an earlier parameter"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_EARLIER_PARAM_DEFAULT, "a", 1)
        ),
        Some(location(SOURCES_EARLIER_PARAM_DEFAULT, "a", 0))
    );

    // A later parameter shadows the enclosing name in the whole parameter
    // environment, and the module `const x` keeps only its own spelling. The
    // reference set is declaration-first, then in source order.
    let snapshot = snapshot_for(SOURCES_LATER_PARAM_SHADOW);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LATER_PARAM_SHADOW, "x", 1, true),
        vec![
            range_of(SOURCES_LATER_PARAM_SHADOW, "x", 2),
            range_of(SOURCES_LATER_PARAM_SHADOW, "x", 1),
            range_of(SOURCES_LATER_PARAM_SHADOW, "x", 3),
        ],
        "the later parameter shadows the module const in the default"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LATER_PARAM_SHADOW, "x", 0, true),
        vec![range_of(SOURCES_LATER_PARAM_SHADOW, "x", 0)],
        "the module const loses the default to the later parameter"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_LATER_PARAM_SHADOW, "x", 1)
        ),
        Some(location(SOURCES_LATER_PARAM_SHADOW, "x", 2)),
        "the default's definition is the later parameter"
    );
}

#[test]
fn computed_pattern_keys_resolve_the_enclosing_scope() {
    let snapshot = snapshot_for(SOURCES_COMPUTED_PATTERN_PARAM);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_COMPUTED_PATTERN_PARAM, "key", 1, true),
        vec![
            range_of(SOURCES_COMPUTED_PATTERN_PARAM, "key", 0),
            range_of(SOURCES_COMPUTED_PATTERN_PARAM, "key", 1),
            range_of(SOURCES_COMPUTED_PATTERN_PARAM, "key", 2),
        ],
        "a computed key is a value use of the enclosing scope"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_COMPUTED_PATTERN_PARAM, "value", 1, true),
        vec![
            range_of(SOURCES_COMPUTED_PATTERN_PARAM, "value", 0),
            range_of(SOURCES_COMPUTED_PATTERN_PARAM, "value", 1),
        ],
        "the pattern leaf still binds"
    );
}

#[test]
fn unclosed_signature_bodies_keep_the_signature_split() {
    let snapshot = snapshot_for(SOURCES_DAMAGED_SIGNATURE);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DAMAGED_SIGNATURE, "x", 1, true),
        vec![
            range_of(SOURCES_DAMAGED_SIGNATURE, "x", 0),
            range_of(SOURCES_DAMAGED_SIGNATURE, "x", 1),
        ],
        "the unclosed body still does not capture its own default"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DAMAGED_SIGNATURE, "x", 2, true),
        vec![
            range_of(SOURCES_DAMAGED_SIGNATURE, "x", 2),
            range_of(SOURCES_DAMAGED_SIGNATURE, "x", 3),
        ]
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_DAMAGED_SIGNATURE, "x", 3)
        ),
        Some(location(SOURCES_DAMAGED_SIGNATURE, "x", 2))
    );
}

// ---------------------------------------------------------------------------
// Type and value namespaces (F2)
//
// A function's type parameters occupy the type space only: a type position
// binds them, a value position never does. The reference keeps the two spaces
// apart (`/tmp/hapx-probe-d` scenarios B6-B8, B11):
//
// ```text
// function f<T>(x: T) { let T = 1; return x; }
//   `<T>` and `x: T` -> refs=[0:11, 0:17];  `let T` -> refs=[1:6]
// function f<T>(x: T) { type T = number; let T = 1; let y: T = T; }
//   `<T>`, `x: T`, `y: T` -> refs=[0:11, 0:17, 3:9]
//   `type T` -> refs=[1:7];  `let T` and `= T` -> refs=[2:6, 3:13]
// class T { v = 1; } function f<T>(x: T) { let a: T; let b = new T(); }
//   `new T()` and the class declaration -> refs=[0:6, 3:14]
// function f<T>(x: T) { return T; }  -> `return T` unresolved (value use)
// ```
//
// The reference's `definition` on a type-parameter token answers *two*
// locations (the type parameter and the value declaration with the same
// name); this crate answers the single binding the caret sits on, which is a
// strict refinement of the same partition — the occurrence sets asserted here
// are identical either way.

/// A type parameter and a same-named value local in one function body.
const SOURCES_TYPE_PARAM_VS_VALUE: &str = concat!(
    "function f<T>(x: T) {\n",
    "  let T = 1;\n",
    "  return x;\n",
    "}\n",
);

/// A local type alias *and* a value local sharing the type parameter's name.
const SOURCES_TYPE_AND_VALUE_LOCALS: &str = concat!(
    "function f<T>(x: T) {\n",
    "  type T = number;\n",
    "  let T = 1;\n",
    "  let y: T = T;\n",
    "  return x;\n",
    "}\n",
);

/// A local interface sharing the type parameter's name.
const SOURCES_INTERFACE_VS_VALUE: &str = concat!(
    "function f<T>(x: T) {\n",
    "  interface T { a: number; }\n",
    "  let T = 1;\n",
    "  let y: T;\n",
    "  return x;\n",
    "}\n",
);

/// A module class whose name matches the function's type parameter.
const SOURCES_CLASS_VS_TYPE_PARAM: &str = concat!(
    "class T { v = 1; }\n",
    "function f<T>(x: T) {\n",
    "  let a: T;\n",
    "  let b = new T();\n",
    "  return x;\n",
    "}\n",
);

/// A value use of a type parameter: no value declaration exists, so the name
/// stays unresolved.
const SOURCES_TYPE_PARAM_AS_VALUE: &str =
    concat!("function f<T>(x: T) {\n", "  return T;\n", "}\n");

#[test]
fn type_parameters_do_not_merge_with_value_locals() {
    let snapshot = snapshot_for(SOURCES_TYPE_PARAM_VS_VALUE);
    let type_set = vec![
        range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 0),
        range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 0, true),
        type_set,
        "the type parameter's declaration answers the type positions only"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 1, true),
        type_set,
        "the parameter annotation binds the type parameter"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 2, true),
        vec![range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 2)],
        "the value declaration keeps its own single occurrence"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 2)
        ),
        Some(location(SOURCES_TYPE_PARAM_VS_VALUE, "T", 2)),
        "the value local does not answer the type parameter's declaration"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 1)
        ),
        Some(location(SOURCES_TYPE_PARAM_VS_VALUE, "T", 0))
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 1),
        vec![
            (range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 0), WRITE),
            (range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 1), READ),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 1),
        type_set,
        "renaming the type parameter leaves the value local alone"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_TYPE_PARAM_VS_VALUE, "T", 2),
        vec![range_of(SOURCES_TYPE_PARAM_VS_VALUE, "T", 2)]
    );
}

#[test]
fn local_type_declarations_keep_the_type_namespace() {
    let snapshot = snapshot_for(SOURCES_TYPE_AND_VALUE_LOCALS);
    // The type parameter keeps every *type* position that is not the local
    // alias's own declaration token; the local alias and the value local stay
    // disjoint from it.
    let type_param_set = vec![
        range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 0),
        range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 1),
        range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 4),
    ];
    let value_set = vec![
        range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 3),
        range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 5),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 0, true),
        type_param_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 1, true),
        type_param_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 4, true),
        type_param_set,
        "a body type annotation still binds the type parameter"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 2, true),
        vec![range_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 2)],
        "the local type alias is its own symbol"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 2)
        ),
        Some(location(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 2))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 3, true),
        value_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_AND_VALUE_LOCALS, "T", 5, true),
        value_set,
        "the value use binds the value local"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 5)
        ),
        Some(location(SOURCES_TYPE_AND_VALUE_LOCALS, "T", 3))
    );

    // A local interface behaves like the local type alias.
    let snapshot = snapshot_for(SOURCES_INTERFACE_VS_VALUE);
    let type_param_set = vec![
        range_of(SOURCES_INTERFACE_VS_VALUE, "T", 0),
        range_of(SOURCES_INTERFACE_VS_VALUE, "T", 1),
        range_of(SOURCES_INTERFACE_VS_VALUE, "T", 4),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_INTERFACE_VS_VALUE, "T", 0, true),
        type_param_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_INTERFACE_VS_VALUE, "T", 2, true),
        vec![range_of(SOURCES_INTERFACE_VS_VALUE, "T", 2)],
        "the local interface is its own symbol"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_INTERFACE_VS_VALUE, "T", 3, true),
        vec![range_of(SOURCES_INTERFACE_VS_VALUE, "T", 3)],
        "the value local is disjoint from the interface"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_INTERFACE_VS_VALUE, "T", 4, true),
        type_param_set
    );
}

#[test]
fn value_uses_of_a_type_parameter_stay_unresolved() {
    let snapshot = snapshot_for(SOURCES_TYPE_PARAM_AS_VALUE);
    assert_eq!(
        position_of(SOURCES_TYPE_PARAM_AS_VALUE, "T", 2),
        lsp_types::Position {
            line: 1,
            character: 9
        }
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PARAM_AS_VALUE, "T", 2, true),
        Vec::new(),
        "a value use never binds a type parameter"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_PARAM_AS_VALUE, "T", 2)
        ),
        None
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_TYPE_PARAM_AS_VALUE, "T", 2),
        Vec::new()
    );
    assert_eq!(
        prepare_rename(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_PARAM_AS_VALUE, "T", 2)
        ),
        None
    );
    // The type positions are unaffected.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PARAM_AS_VALUE, "T", 1, true),
        vec![
            range_of(SOURCES_TYPE_PARAM_AS_VALUE, "T", 0),
            range_of(SOURCES_TYPE_PARAM_AS_VALUE, "T", 1),
        ]
    );
}

#[test]
fn class_names_stay_in_the_value_namespace_next_to_a_type_parameter() {
    let snapshot = snapshot_for(SOURCES_CLASS_VS_TYPE_PARAM);
    let class_set = vec![
        range_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 0),
        range_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 4),
    ];
    let type_param_set = vec![
        range_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 1),
        range_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 2),
        range_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_VS_TYPE_PARAM, "T", 0, true),
        class_set,
        "the class is a value: `new T()` binds it, the type positions do not"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_VS_TYPE_PARAM, "T", 4, true),
        class_set
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_VS_TYPE_PARAM, "T", 4)
        ),
        Some(location(SOURCES_CLASS_VS_TYPE_PARAM, "T", 0))
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_VS_TYPE_PARAM, "T", 1, true),
        type_param_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_VS_TYPE_PARAM, "T", 3, true),
        type_param_set,
        "a body type annotation binds the type parameter, not the class"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_CLASS_VS_TYPE_PARAM, "T", 4),
        class_set
    );
}

// ---------------------------------------------------------------------------
// `var` hoisting (F4)
//
// JavaScript `var` is function-scoped: a `var` declared inside a block belongs
// to the nearest enclosing function (or the module), so a read after the block
// binds it. Probed against DevEco `26.0.0.821`
// (`/tmp/hapx-probe-d/scenarios.json` scenarios C1-C5, C9):
//
// ```text
// function f() { { var v = 1; } return v; }
//   both carets -> refs=[1:8, 2:9]
// function outer() { let v = 0; function inner() { var v = 1; return v; } ... }
//   inner's var -> refs=[2:25, 2:39]; outer's let -> refs=[1:6, 3:19]
// { var v = 1; } let w = v;   -> refs=[0:6, 1:8]  (the module is the home)
// ```
//
// A `var` merges with a same-named `var` or parameter of its home function
// (F6), wherever the earlier declaration sits — the home body itself or an
// earlier block. Probed against DevEco `26.0.0.821` (`/tmp/hapx-probe-a`,
// 2026-09-19), caret by caret:
//
// ```text
// function f(x: number) { { var x = 1; } return x; }
//   every caret -> refs=[0:11, 1:8, 2:9]
// function f(x: number) { var x = 1; return x; }
//   every caret -> refs=[0:11, 1:6, 2:9]
// function f() { { var y = 1; } { var y = 2; } return y; }
//   every caret -> refs=[1:8, 2:8, 3:9]
// ```
//
// One shape stays a divergence, disclosed on the tests below: the reference's
// `definition` answers *both* declaration tokens of a merged variable (a
// multi-declaration symbol), while this crate's symbol identity is one name
// range and answers the first declaration. `references` and
// `documentHighlight` — the occurrence contract this suite owns — match.

/// A `var` in a block read after the block.
const SOURCES_VAR_BLOCK: &str = concat!(
    "function f() {\n",
    "  { var value = 1; }\n",
    "  return value;\n",
    "}\n",
);

/// A nested function's `var` is that function's, not the outer body's.
const SOURCES_VAR_NESTED_FUNCTION: &str = concat!(
    "function outer() {\n",
    "  let value = 0;\n",
    "  function inner() { var value = 1; return value; }\n",
    "  return inner() + value;\n",
    "}\n",
);

/// A `var` in a control-flow block and a `var` loop head both hoist.
const SOURCES_VAR_CONTROL_FLOW: &str = concat!(
    "function f() {\n",
    "  if (true) { var value = 1; }\n",
    "  for (var index = 0; index < value; index++) { }\n",
    "  return index + value;\n",
    "}\n",
);

/// A module-level block's `var` hoists to the module scope.
const SOURCES_VAR_MODULE_BLOCK: &str = "{ var value = 1; }\nlet w = value;\n";

/// F6: a block `var` of a parameter's name is the same variable as that
/// parameter.
const SOURCES_VAR_PARAM_MERGE: &str = concat!(
    "function f(x: number) {\n",
    "  { var x = 1; }\n",
    "  return x;\n",
    "}\n",
);

/// The same merge when the `var` sits in the function body itself.
const SOURCES_VAR_PARAM_SAME_BLOCK: &str = concat!(
    "function f(x: number) {\n",
    "  var x = 1;\n",
    "  return x;\n",
    "}\n",
);

/// Two `var`s of one name in sibling blocks are one variable.
const SOURCES_VAR_SIBLING_BLOCKS: &str = concat!(
    "function f() {\n",
    "  { var y = 1; }\n",
    "  { var y = 2; }\n",
    "  return y;\n",
    "}\n",
);

#[test]
fn var_declarations_merge_with_a_same_named_parameter() {
    // Probed (DevEco `26.0.0.821`, `/tmp/hapx-probe-a`): the reference
    // answers `refs=[0:11, 1:8, 2:9]` on every caret — the parameter, the
    // block's `var` and the read are one variable.
    for source in [SOURCES_VAR_PARAM_MERGE, SOURCES_VAR_PARAM_SAME_BLOCK] {
        let snapshot = snapshot_for(source);
        let expected = vec![
            range_of(source, "x", 0),
            range_of(source, "x", 1),
            range_of(source, "x", 2),
        ];
        for occurrence in 0..3 {
            assert_eq!(
                reference_ranges(&snapshot, source, "x", occurrence, true),
                expected,
                "the parameter and the `var` are one variable (caret #{occurrence})"
            );
            assert_eq!(
                highlights(&snapshot, source, "x", occurrence),
                vec![
                    (range_of(source, "x", 0), WRITE),
                    (range_of(source, "x", 1), WRITE),
                    (range_of(source, "x", 2), READ),
                ],
                "every spelling highlights as the merged variable (caret #{occurrence})"
            );
        }
        assert_eq!(
            rename_ranges(&snapshot, source, "x", 2),
            expected,
            "renaming from the read rewrites the parameter and the `var`"
        );
        // Disclosed divergence: the reference's `definition` answers both
        // declaration tokens (0:11 and the `var`); this crate's symbol
        // identity is a single name range, so it answers the merged
        // binding's first declaration — the parameter for both shapes.
        assert_eq!(
            definition(&snapshot, URI, position_of(source, "x", 1)),
            Some(location(source, "x", 0)),
        );
    }
}

// ---------------------------------------------------------------------------
// `function` vs `var`/`let`/`const`/parameter precedence (F5)
//
// A *use* binds the reference's precedence order, probed against DevEco
// `26.0.0.821` (`/tmp/hapx-probe-a`, 2026-09-19, scenarios P01-P22 and
// Q01-Q12; all of them answer as below):
//
// ```text
// function f() { var g = 1; function g() { return 2; } return g; }
//   var token      -> def=[1:6]  refs=[1:6]        (the var is isolated)
//   function token -> def=[2:11] refs=[2:11, 3:9]
//   read           -> def=[2:11] refs=[2:11, 3:9]  (the function owns it)
// function f() { let m = 1; function m() {…} return m; }   same shape
// function f() { const q = 1; function q() {…} return q; } same shape
// function f(x: number) { function x() {…} return x; }
//   read -> def=[0:11] refs=[0:11, 2:9]            (the parameter wins)
// function f() { var h = 1; let h = 2; return h; }
//   read -> def=[1:6]  refs=[1:6, 3:9]             (the first declaration)
// ```
//
// Two residuals are disclosed rather than asserted: the reference's
// `definition` answers *every* declaration token of a merged name (this
// crate's symbol identity is one name range), and the reference merges two
// same-scope `function`s — and a `function` with a `class` of the same name —
// into one symbol (this crate keeps each declaration token on its own set).

/// `var` then `function` of the same name.
const SOURCES_VAR_VS_FUNCTION: &str = concat!(
    "function f() {\n",
    "  var g = 1;\n",
    "  function g() { return 2; }\n",
    "  return g;\n",
    "}\n",
);

/// `let` then `function` of the same name.
const SOURCES_LET_VS_FUNCTION: &str = concat!(
    "function f() {\n",
    "  let m = 1;\n",
    "  function m() { return 2; }\n",
    "  return m;\n",
    "}\n",
);

/// `const` then `function` of the same name.
const SOURCES_CONST_VS_FUNCTION: &str = concat!(
    "function f() {\n",
    "  const q = 1;\n",
    "  function q() { return 2; }\n",
    "  return q;\n",
    "}\n",
);

/// The reverse order: the function comes first and keeps owning the name.
const SOURCES_FUNCTION_VS_VAR: &str = concat!(
    "function f() {\n",
    "  function g() { return 2; }\n",
    "  var g = 1;\n",
    "  return g;\n",
    "}\n",
);

/// A function declaration inside a block still owns the block's uses.
const SOURCES_BLOCK_LET_VS_FUNCTION: &str = concat!(
    "function f() {\n",
    "  { let m = 1; function m() { return 2; } return m; }\n",
    "}\n",
);

/// A parameter owns the name against a body function declaration.
const SOURCES_PARAM_VS_FUNCTION: &str = concat!(
    "function f(x: number) {\n",
    "  function x() { return 2; }\n",
    "  return x;\n",
    "}\n",
);

#[test]
fn function_declarations_own_the_name_against_var_let_and_const() {
    for (source, needle) in [
        (SOURCES_VAR_VS_FUNCTION, "g"),
        (SOURCES_LET_VS_FUNCTION, "m"),
        (SOURCES_CONST_VS_FUNCTION, "q"),
    ] {
        let snapshot = snapshot_for(source);
        // The earlier declaration answers only its own token.
        assert_eq!(
            reference_ranges(&snapshot, source, needle, 0, true),
            vec![range_of(source, needle, 0)],
            "{needle}: the var/let/const token is isolated ({source:?})"
        );
        assert_eq!(
            highlights(&snapshot, source, needle, 0),
            vec![(range_of(source, needle, 0), WRITE)],
            "{needle}: the isolated declaration is its own write ({source:?})"
        );
        // The function owns its own token and every read.
        let function_set = vec![range_of(source, needle, 1), range_of(source, needle, 2)];
        for occurrence in 1..3 {
            assert_eq!(
                reference_ranges(&snapshot, source, needle, occurrence, true),
                function_set,
                "{needle}: the function owns the read (caret #{occurrence})"
            );
            assert_eq!(
                definition(&snapshot, URI, position_of(source, needle, occurrence)),
                Some(location(source, needle, 1)),
                "{needle}: the read navigates to the function (caret #{occurrence})"
            );
        }
        assert_eq!(
            rename_ranges(&snapshot, source, needle, 2),
            function_set,
            "{needle}: renaming from the read rewrites the function and the read"
        );
    }
}

#[test]
fn function_precedence_is_order_independent_and_scope_local() {
    // The function keeps the name when it is declared first.
    let source = SOURCES_FUNCTION_VS_VAR;
    let snapshot = snapshot_for(source);
    assert_eq!(
        reference_ranges(&snapshot, source, "g", 2, true),
        vec![range_of(source, "g", 0), range_of(source, "g", 2)]
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "g", 1, true),
        vec![range_of(source, "g", 1)],
        "the later var answers only its own token"
    );

    // Inside a block the same rule holds for the block's own function.
    let source = SOURCES_BLOCK_LET_VS_FUNCTION;
    let snapshot = snapshot_for(source);
    assert_eq!(
        reference_ranges(&snapshot, source, "m", 2, true),
        vec![range_of(source, "m", 1), range_of(source, "m", 2)]
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "m", 0, true),
        vec![range_of(source, "m", 0)]
    );

    // A parameter still owns the name: the body function does not steal it.
    let source = SOURCES_PARAM_VS_FUNCTION;
    let snapshot = snapshot_for(source);
    assert_eq!(
        reference_ranges(&snapshot, source, "x", 2, true),
        vec![range_of(source, "x", 0), range_of(source, "x", 2)],
        "the read binds the parameter"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "x", 1, true),
        vec![range_of(source, "x", 1)],
        "the body function answers only its own token"
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "x", 2)),
        Some(location(source, "x", 0))
    );
}

#[test]
fn sibling_block_vars_merge_into_one_variable() {
    // Probed: the reference answers `refs=[1:8, 2:8, 3:9]` on every caret.
    let source = SOURCES_VAR_SIBLING_BLOCKS;
    let snapshot = snapshot_for(source);
    let expected = vec![
        range_of(source, "y", 0),
        range_of(source, "y", 1),
        range_of(source, "y", 2),
    ];
    for occurrence in 0..3 {
        assert_eq!(
            reference_ranges(&snapshot, source, "y", occurrence, true),
            expected,
            "both block `var`s and the read are one variable (caret #{occurrence})"
        );
    }
    assert_eq!(
        rename_ranges(&snapshot, source, "y", 1),
        expected,
        "the second block's `var` renames with the first"
    );
    // Disclosed divergence: the reference's `definition` answers both
    // declaration tokens; this crate answers the first.
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "y", 1)),
        Some(location(source, "y", 0)),
    );
}

#[test]
fn var_declarations_hoist_to_their_function_scope() {
    let snapshot = snapshot_for(SOURCES_VAR_BLOCK);
    let expected = vec![
        range_of(SOURCES_VAR_BLOCK, "value", 0),
        range_of(SOURCES_VAR_BLOCK, "value", 1),
    ];
    for occurrence in 0..2 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_VAR_BLOCK, "value", occurrence, true),
            expected,
            "the block's var and the outer read are one binding (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_VAR_BLOCK, "value", 1)),
        Some(location(SOURCES_VAR_BLOCK, "value", 0))
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_VAR_BLOCK, "value", 1),
        vec![
            (range_of(SOURCES_VAR_BLOCK, "value", 0), WRITE),
            (range_of(SOURCES_VAR_BLOCK, "value", 1), READ),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_VAR_BLOCK, "value", 1),
        expected
    );

    // A module-level block's `var` is a module binding.
    let snapshot = snapshot_for(SOURCES_VAR_MODULE_BLOCK);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VAR_MODULE_BLOCK, "value", 1, true),
        vec![
            range_of(SOURCES_VAR_MODULE_BLOCK, "value", 0),
            range_of(SOURCES_VAR_MODULE_BLOCK, "value", 1),
        ]
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_VAR_MODULE_BLOCK, "value", 1)
        ),
        Some(location(SOURCES_VAR_MODULE_BLOCK, "value", 0))
    );
}

#[test]
fn var_hoisting_stops_at_the_nearest_function() {
    let snapshot = snapshot_for(SOURCES_VAR_NESTED_FUNCTION);
    // The inner function's `var value` and its read are one set.
    let inner_set = vec![
        range_of(SOURCES_VAR_NESTED_FUNCTION, "value", 1),
        range_of(SOURCES_VAR_NESTED_FUNCTION, "value", 2),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VAR_NESTED_FUNCTION, "value", 1, true),
        inner_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VAR_NESTED_FUNCTION, "value", 2, true),
        inner_set
    );
    // The outer `let value` keeps its declaration and the outer read.
    let outer_set = vec![
        range_of(SOURCES_VAR_NESTED_FUNCTION, "value", 0),
        range_of(SOURCES_VAR_NESTED_FUNCTION, "value", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VAR_NESTED_FUNCTION, "value", 0, true),
        outer_set,
        "the nested var does not escape into the outer body"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VAR_NESTED_FUNCTION, "value", 3, true),
        outer_set
    );

    // A `let` in a block still does not hoist: the outer read stays
    // unresolved, so the new rule is `var`-only.
    const LET_IN_BLOCK: &str = concat!(
        "function f() {\n",
        "  { let value = 1; }\n",
        "  return value;\n",
        "}\n",
    );
    let snapshot = snapshot_for(LET_IN_BLOCK);
    assert_eq!(
        reference_ranges(&snapshot, LET_IN_BLOCK, "value", 1, true),
        Vec::new(),
        "a block-scoped let never escapes its block"
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(LET_IN_BLOCK, "value", 1)),
        None
    );

    let snapshot = snapshot_for(SOURCES_VAR_CONTROL_FLOW);
    let hoisted = vec![
        range_of(SOURCES_VAR_CONTROL_FLOW, "value", 0),
        range_of(SOURCES_VAR_CONTROL_FLOW, "value", 1),
        range_of(SOURCES_VAR_CONTROL_FLOW, "value", 2),
    ];
    for occurrence in 0..3 {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_VAR_CONTROL_FLOW,
                "value",
                occurrence,
                true
            ),
            hoisted,
            "a control-flow block's var hoists (caret #{occurrence})"
        );
    }
    let index_set = vec![
        range_of(SOURCES_VAR_CONTROL_FLOW, "index", 0),
        range_of(SOURCES_VAR_CONTROL_FLOW, "index", 1),
        range_of(SOURCES_VAR_CONTROL_FLOW, "index", 2),
        range_of(SOURCES_VAR_CONTROL_FLOW, "index", 3),
    ];
    for occurrence in 0..4 {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_VAR_CONTROL_FLOW,
                "index",
                occurrence,
                true
            ),
            index_set,
            "a var in a for head hoists (caret #{occurrence})"
        );
    }
}

// ---------------------------------------------------------------------------
// Labels are their own symbol (F3)
//
// A `label:` names a statement, not a value, and the reference keeps it
// disjoint from a same-named declaration of the surrounding scopes (probed:
// `/tmp/hapx-probe-d` scenarios C6-C8 against DevEco `26.0.0.821`):
//
// ```text
// function outer() { … } function host() { outer: for (…) { break outer; } return outer(); }
//   the label token and the `break outer` target -> refs=[4:2, 5:23]
//   the function declaration and the call          -> refs=[0:9, 7:9]
// let tick = 1; function f() { tick: { break tick; } return tick; }
//   the label and its break target -> refs=[2:2, 2:16]
//   the module `let tick`          -> refs=[0:4, 3:9]
// ```
//
// One divergence is left unasserted as a *reference quirk*: DevEco answers no
// `definition` on the label's own declaration token (a label is not a
// declaration node there) while this crate answers the label itself.
// Go-to-definition from a `break`/`continue` target — the direction that
// matters — reaches the label exactly as the reference does.

/// A label shadowing a top-level function of the same name.
const SOURCES_LABEL_VS_FUNCTION: &str = concat!(
    "function outer() {\n",
    "  return 1;\n",
    "}\n",
    "function host() {\n",
    "  outer: for (let i = 0; i < 3; i++) {\n",
    "    if (i > 1) { break outer; }\n",
    "  }\n",
    "  return outer();\n",
    "}\n",
);

/// A `continue` target of a loop label.
const SOURCES_CONTINUE_LABEL: &str = concat!(
    "function f() {\n",
    "  loop: for (let i = 0; i < 3; i++) {\n",
    "    continue loop;\n",
    "  }\n",
    "  return 1;\n",
    "}\n",
);

/// A label whose name is also a module binding, with a value read of it.
const SOURCES_LABEL_VS_VALUE: &str = concat!(
    "let tick = 1;\n",
    "function f() {\n",
    "  tick: { break tick; }\n",
    "  return tick;\n",
    "}\n",
);

#[test]
fn labels_do_not_merge_with_a_same_named_function() {
    let snapshot = snapshot_for(SOURCES_LABEL_VS_FUNCTION);
    let label_set = vec![
        range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 1),
        range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 2),
    ];
    for occurrence in [1, 2] {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_LABEL_VS_FUNCTION,
                "outer",
                occurrence,
                true
            ),
            label_set,
            "the label declaration and its break target are one symbol (caret #{occurrence})"
        );
    }
    let function_set = vec![
        range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 0),
        range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 3),
    ];
    for occurrence in [0, 3] {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_LABEL_VS_FUNCTION,
                "outer",
                occurrence,
                true
            ),
            function_set,
            "the label is not an occurrence of the function (caret #{occurrence})"
        );
    }
    // A `break` target reaches the label.
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_LABEL_VS_FUNCTION, "outer", 2)
        ),
        Some(location(SOURCES_LABEL_VS_FUNCTION, "outer", 1))
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_LABEL_VS_FUNCTION, "outer", 2),
        label_set
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_LABEL_VS_FUNCTION, "outer", 0),
        function_set,
        "renaming the function leaves the label alone"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_LABEL_VS_FUNCTION, "outer", 1)
            .into_iter()
            .map(|(range, _)| range)
            .collect::<Vec<_>>(),
        vec![
            range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 1),
            range_of(SOURCES_LABEL_VS_FUNCTION, "outer", 2),
        ]
    );
}

#[test]
fn continue_labels_and_value_uses_stay_apart() {
    let snapshot = snapshot_for(SOURCES_CONTINUE_LABEL);
    let loop_set = vec![
        range_of(SOURCES_CONTINUE_LABEL, "loop", 0),
        range_of(SOURCES_CONTINUE_LABEL, "loop", 1),
    ];
    for occurrence in [0, 1] {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_CONTINUE_LABEL, "loop", occurrence, true),
            loop_set,
            "a continue target binds its label (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CONTINUE_LABEL, "loop", 1)
        ),
        Some(location(SOURCES_CONTINUE_LABEL, "loop", 0))
    );

    // A value use of the label's name is not a label occurrence.
    let snapshot = snapshot_for(SOURCES_LABEL_VS_VALUE);
    let label_set = vec![
        range_of(SOURCES_LABEL_VS_VALUE, "tick", 1),
        range_of(SOURCES_LABEL_VS_VALUE, "tick", 2),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LABEL_VS_VALUE, "tick", 1, true),
        label_set
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_LABEL_VS_VALUE, "tick", 2, true),
        label_set
    );
    let value_set = vec![
        range_of(SOURCES_LABEL_VS_VALUE, "tick", 0),
        range_of(SOURCES_LABEL_VS_VALUE, "tick", 3),
    ];
    for occurrence in [0, 3] {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_LABEL_VS_VALUE, "tick", occurrence, true),
            value_set,
            "the module binding keeps its own set (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_LABEL_VS_VALUE, "tick", 3)
        ),
        Some(location(SOURCES_LABEL_VS_VALUE, "tick", 0))
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_LABEL_VS_VALUE, "tick", 2),
        label_set
    );
}

// ---------------------------------------------------------------------------
// Review follow-up: the signature region keeps the function declarations the
// function scope hoists
//
// The signature region hides the body's *block-scoped* declarations, but a
// `function` declaration belongs to the function scope itself — the enclosing
// scope of the parameter environment — so a default value still sees it
// (probed: DevEco `26.0.0.821` standardIndex.js):
//
// ```text
// function f(cb = helper) { function helper() {…} return cb; }
//   `helper` in `cb = helper` -> def=[1:11]; refs=[0:16, 1:11]
// function f(y = v) { var v = 1; return y + v; }
//   `v` in `y = v`          -> def=[]; refs=[]   (the body var is not visible)
// function f(y = C) { class C {} return y; }
//   `C` in `y = C`          -> def=[]; refs=[]   (the body class is not visible)
// ```

/// A default value naming a *body* function declaration.
const SOURCES_DEFAULT_BODY_FUNCTION: &str = concat!(
    "function f(cb = helper) {\n",
    "  function helper() { return 1; }\n",
    "  return cb;\n",
    "}\n",
);

/// A default value naming a body `var` and a body class: both stay invisible.
const SOURCES_DEFAULT_BODY_VAR: &str = concat!(
    "function f(y = v) {\n",
    "  var v = 1;\n",
    "  return y + v;\n",
    "}\n",
);

const SOURCES_DEFAULT_BODY_CLASS: &str = concat!(
    "function f(y = C) {\n",
    "  class C {}\n",
    "  return y;\n",
    "}\n",
);

#[test]
fn parameter_defaults_see_body_function_declarations_not_block_bindings() {
    let snapshot = snapshot_for(SOURCES_DEFAULT_BODY_FUNCTION);
    // Declaration first, then source order — the crate's occurrence order.
    let body_set = vec![
        range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 1),
        range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0, true),
        body_set,
        "the default resolves the body function the function scope hoists"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0)
        ),
        Some(location(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 1))
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_DEFAULT_BODY_FUNCTION, "helper", 1),
        vec![
            (range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0), READ),
            (range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 1), WRITE),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0),
        vec![
            range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 0),
            range_of(SOURCES_DEFAULT_BODY_FUNCTION, "helper", 1),
        ],
        "rename rewrites the default and the body declaration"
    );

    // A body `var` and a body class stay block-scoped: the default names
    // nothing, and the body declaration keeps its own occurrences.
    let snapshot = snapshot_for(SOURCES_DEFAULT_BODY_VAR);
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_DEFAULT_BODY_VAR, "v", 0)
        ),
        None,
        "the default of a body var answers nothing"
    );
    assert!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_BODY_VAR, "v", 0, true).is_empty(),
        "the default of a body var has no occurrences"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_BODY_VAR, "v", 1, true),
        vec![
            range_of(SOURCES_DEFAULT_BODY_VAR, "v", 1),
            range_of(SOURCES_DEFAULT_BODY_VAR, "v", 2),
        ],
        "the body var keeps its declaration and the body read"
    );

    let snapshot = snapshot_for(SOURCES_DEFAULT_BODY_CLASS);
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_DEFAULT_BODY_CLASS, "C", 0)
        ),
        None,
        "the default of a body class answers nothing"
    );
    assert!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_BODY_CLASS, "C", 0, true).is_empty(),
        "the default of a body class has no occurrences"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_DEFAULT_BODY_CLASS, "C", 1, true),
        vec![range_of(SOURCES_DEFAULT_BODY_CLASS, "C", 1)],
        "the body class keeps its own declaration"
    );
}

// ---------------------------------------------------------------------------
// Review follow-up: a type predicate's subject is a value occurrence (F2 fix,
// second review)
//
// `x is T` and `asserts x is T` sit inside the return-type annotation, but
// their subject names the *parameter* (probed: DevEco `26.0.0.821`
// standardIndex.js):
//
// ```text
// class Foo {} function isFoo(x: unknown): x is Foo { return x instanceof Foo; }
//   `x` -> refs=[1:15, 1:28, 2:9]   (parameter, predicate subject, body read)
//   `Foo` -> refs=[0:6, 1:33, 2:22]
// function check(x: unknown): asserts x is Foo {}
//   `x` -> refs=[1:11, 1:32]
// ```

const SOURCES_TYPE_PREDICATE: &str = concat!(
    "class Foo {}\n",
    "function isFoo(x: unknown): x is Foo {\n",
    "  return x instanceof Foo;\n",
    "}\n",
);

const SOURCES_ASSERTS_PREDICATE: &str = concat!(
    "class Foo {}\n",
    "function check(x: unknown): asserts x is Foo {\n",
    "  return;\n",
    "}\n",
);

#[test]
fn type_predicate_subjects_bind_their_parameter() {
    let snapshot = snapshot_for(SOURCES_TYPE_PREDICATE);
    let parameter_set = vec![
        range_of(SOURCES_TYPE_PREDICATE, "x", 0),
        range_of(SOURCES_TYPE_PREDICATE, "x", 1),
        range_of(SOURCES_TYPE_PREDICATE, "x", 2),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PREDICATE, "x", 0, true),
        parameter_set,
        "the predicate subject and the body read belong to the parameter"
    );
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_TYPE_PREDICATE, "x", 1)),
        Some(location(SOURCES_TYPE_PREDICATE, "x", 0)),
        "the predicate subject navigates to the parameter"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_TYPE_PREDICATE, "x", 0),
        vec![
            (range_of(SOURCES_TYPE_PREDICATE, "x", 0), WRITE),
            (range_of(SOURCES_TYPE_PREDICATE, "x", 1), READ),
            (range_of(SOURCES_TYPE_PREDICATE, "x", 2), READ),
        ]
    );
    // The predicate's *type* is ordinary type syntax.
    let foo_set = vec![
        range_of(SOURCES_TYPE_PREDICATE, "Foo", 0),
        range_of(SOURCES_TYPE_PREDICATE, "Foo", 1),
        range_of(SOURCES_TYPE_PREDICATE, "Foo", 2),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_PREDICATE, "Foo", 1, true),
        foo_set
    );

    let snapshot = snapshot_for(SOURCES_ASSERTS_PREDICATE);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_ASSERTS_PREDICATE, "x", 0, true),
        vec![
            range_of(SOURCES_ASSERTS_PREDICATE, "x", 0),
            range_of(SOURCES_ASSERTS_PREDICATE, "x", 1),
        ],
        "an `asserts x` assertion's subject binds the parameter too"
    );
}

// ---------------------------------------------------------------------------
// Second verification: a heritage clause's callee is a *value* occurrence
//
// The first cut of the class-header fix read the whole `extends` clause as
// type syntax, so a base named by a value-only declaration stopped resolving
// (`const Base = class {}; class Derived extends Base {}` returned nothing
// while the reference and the pre-fix revision both bound the const). A
// class's heritage clause is an *expression*: the callee names the base
// constructor, and the reference resolves the value there while leaving a
// type-only name unresolved (`/tmp/hapx-probe-e`, DevEco
// `26.0.0.821` standardIndex.js, each document a module):
//
// ```text
// function Base(): void {}            class Derived extends Base {}
//   `Base` in the heritage -> def=[0:9]; refs=[0:9, 1:22]
// const Base = class {};              class Derived extends Base {}
//   `Base` in the heritage -> def=[0:6]; refs=[0:6, 1:22]
// function make(Base: unknown) { class Derived extends Base {} return Base; }
//   `Base` in the heritage -> refs=[0:14, 1:24, 2:9]
// interface I { a: number }           class Derived extends I {}
//   `I` in the heritage -> refs=[1:22] only (the type never joins)
// interface Local { a: number }       class Derived extends Array<Local> {}
//   `Local` -> refs=[0:10, 1:33]      (the clause's type arguments stay types)
// ```
//
// Disclosed residual: on a type-only heritage token the reference still
// answers the *definition* (`interface Base …; class Derived extends Base {}`
// -> the interface) while its `references` stay the token itself. This crate
// has one occurrence set per symbol, so it answers nothing there; the
// assertion below pins that miss, not the reference's split answer.

const SOURCES_VALUE_HERITAGE: &str = concat!(
    "const Base = class {};\n",
    "class Derived extends Base {\n",
    "}\n",
);

const SOURCES_TYPE_HERITAGE: &str = concat!(
    "interface Base { a: number }\n",
    "class Derived extends Base {\n",
    "}\n",
);

const SOURCES_HERITAGE_TYPE_ARGUMENTS: &str = concat!(
    "interface Local { a: number }\n",
    "class Derived extends Array<Local> {\n",
    "}\n",
);

#[test]
fn a_heritage_callee_is_a_value_occurrence_not_a_type_occurrence() {
    let snapshot = snapshot_for(SOURCES_VALUE_HERITAGE);
    let value_set = vec![
        range_of(SOURCES_VALUE_HERITAGE, "Base", 0),
        range_of(SOURCES_VALUE_HERITAGE, "Base", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VALUE_HERITAGE, "Base", 0, true),
        value_set,
        "the base's value declaration owns the heritage token"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_VALUE_HERITAGE, "Base", 1)
        ),
        Some(location(SOURCES_VALUE_HERITAGE, "Base", 0)),
        "the heritage token navigates to the value declaration"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_VALUE_HERITAGE, "Base", 1),
        vec![
            (range_of(SOURCES_VALUE_HERITAGE, "Base", 0), WRITE),
            (range_of(SOURCES_VALUE_HERITAGE, "Base", 1), READ),
        ]
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_VALUE_HERITAGE, "Base", 1),
        value_set,
        "rename rewrites the heritage token too"
    );

    // A type-only base never joins the type's occurrence set (the reference
    // keeps the interface's set to the declaration alone), so this crate — one
    // occurrence set per symbol — answers nothing at the heritage token. The
    // reference's `definition` there is the interface; that split answer is
    // the disclosed residual, not a shape we can express.
    let snapshot = snapshot_for(SOURCES_TYPE_HERITAGE);
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_TYPE_HERITAGE, "Base", 1)
        ),
        None,
        "the heritage token is not part of the interface's occurrence set"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_TYPE_HERITAGE, "Base", 0, true),
        vec![range_of(SOURCES_TYPE_HERITAGE, "Base", 0)],
        "the interface keeps only its own declaration"
    );

    // The heritage's type arguments stay type syntax.
    let snapshot = snapshot_for(SOURCES_HERITAGE_TYPE_ARGUMENTS);
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_HERITAGE_TYPE_ARGUMENTS, "Local", 0, true),
        vec![
            range_of(SOURCES_HERITAGE_TYPE_ARGUMENTS, "Local", 0),
            range_of(SOURCES_HERITAGE_TYPE_ARGUMENTS, "Local", 1),
        ],
        "a type argument inside the heritage still binds"
    );
}

// ---------------------------------------------------------------------------
// Review follow-up: class headers and constructor type arguments are type
// syntax
//
// A class/struct header is a flat token run in this CST, so the namespace
// index reads its type-parameter list and heritage clauses off the tokens
// (probed: DevEco `26.0.0.821` standardIndex.js):
//
// ```text
// function outer<T>() { class C extends Array<T> {} return new C(); }
//   `T` -> refs=[0:15, 1:24]         (the function's type parameter)
// function outer() {
//   interface I { a: number }
//   class C<T extends I> { value: T; }
//   let item: C<I> = new C<I>();
// }
//   `I` -> refs=[1:12, 2:20, 5:11, 5:22]   (declaration, constraint,
//                                            annotation, constructor argument)
// ```
//
// A class's *own* type parameter stays the pre-existing gap this suite does
// not own: it is not bound as a symbol, so its spellings resolve nothing.

const SOURCES_CLASS_HERITAGE_TYPE_PARAM: &str = concat!(
    "function outer<T>() {\n",
    "  class C extends Array<T> {\n",
    "  }\n",
    "  return new C();\n",
    "}\n",
);

const SOURCES_CLASS_HEADER_TYPES: &str = concat!(
    "function outer() {\n",
    "  interface I { a: number }\n",
    "  class C<T extends I> {\n",
    "    value: T;\n",
    "  }\n",
    "  let item: C<I> = new C<I>();\n",
    "  return item;\n",
    "}\n",
);

#[test]
fn class_heritage_and_type_arguments_stay_type_occurrences() {
    let snapshot = snapshot_for(SOURCES_CLASS_HERITAGE_TYPE_PARAM);
    let type_parameter_set = vec![
        range_of(SOURCES_CLASS_HERITAGE_TYPE_PARAM, "T", 0),
        range_of(SOURCES_CLASS_HERITAGE_TYPE_PARAM, "T", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_HERITAGE_TYPE_PARAM, "T", 0, true),
        type_parameter_set,
        "the heritage clause is a type occurrence of the function's type parameter"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_HERITAGE_TYPE_PARAM, "T", 1)
        ),
        Some(location(SOURCES_CLASS_HERITAGE_TYPE_PARAM, "T", 0))
    );

    let snapshot = snapshot_for(SOURCES_CLASS_HEADER_TYPES);
    let interface_set = vec![
        range_of(SOURCES_CLASS_HEADER_TYPES, "I", 0),
        range_of(SOURCES_CLASS_HEADER_TYPES, "I", 1),
        range_of(SOURCES_CLASS_HEADER_TYPES, "I", 2),
        range_of(SOURCES_CLASS_HEADER_TYPES, "I", 3),
    ];
    for occurrence in 0..4 {
        assert_eq!(
            reference_ranges(&snapshot, SOURCES_CLASS_HEADER_TYPES, "I", occurrence, true),
            interface_set,
            "the local interface keeps its constraint, annotation and constructor argument (caret #{occurrence})"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_HEADER_TYPES, "I", 1)
        ),
        Some(location(SOURCES_CLASS_HEADER_TYPES, "I", 0)),
        "the constraint navigates to the local interface"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_HEADER_TYPES, "I", 3)
        ),
        Some(location(SOURCES_CLASS_HEADER_TYPES, "I", 0)),
        "the constructor type argument navigates to the local interface"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_CLASS_HEADER_TYPES, "I", 2),
        interface_set,
        "rename rewrites every type position of the local interface"
    );
}

// ---------------------------------------------------------------------------
// Review follow-up: the document-symbol fallback keeps the two spaces apart
//
// A top-level type declaration is also a document symbol, and the fallback
// used to answer it in a *value* position, merging the spaces the rest of the
// fix separates (probed: DevEco `26.0.0.821` standardIndex.js):
//
// ```text
// type A = number; let v: A = 1; let w = A;
//   `A` in `let w = A` -> def=[]; refs=[]  (a value use of a type-only name)
//   the type alias     -> refs=[0:5, 1:7]
// interface I { a: number } let I = 1; let x: I = { a: I };
//   the interface -> refs=[0:10, 2:7];  the const -> refs=[1:4, 2:16]
// ```

const SOURCES_VALUE_USE_OF_TYPE_ALIAS: &str =
    concat!("type A = number;\n", "let v: A = 1;\n", "let w = A;\n",);

const SOURCES_INTERFACE_AND_VALUE_SAME_NAME: &str = concat!(
    "interface I { a: number }\n",
    "let I = 1;\n",
    "let x: I = { a: I };\n",
);

#[test]
fn value_uses_of_type_only_declarations_stay_unresolved() {
    let snapshot = snapshot_for(SOURCES_VALUE_USE_OF_TYPE_ALIAS);
    let type_set = vec![
        range_of(SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 0),
        range_of(SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 0, true),
        type_set,
        "the type alias keeps its type positions only"
    );
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 1, true),
        type_set
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 2)
        ),
        None,
        "a value use of a type alias answers no declaration"
    );
    assert!(
        reference_ranges(&snapshot, SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 2, true).is_empty(),
        "a value use of a type alias has no occurrences"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_VALUE_USE_OF_TYPE_ALIAS, "A", 0),
        type_set,
        "renaming the type alias leaves the value use alone"
    );
}

#[test]
fn a_legal_type_and_value_pair_keeps_disjoint_occurrence_sets() {
    let snapshot = snapshot_for(SOURCES_INTERFACE_AND_VALUE_SAME_NAME);
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_INTERFACE_AND_VALUE_SAME_NAME,
            "I",
            0,
            true
        ),
        vec![
            range_of(SOURCES_INTERFACE_AND_VALUE_SAME_NAME, "I", 0),
            range_of(SOURCES_INTERFACE_AND_VALUE_SAME_NAME, "I", 2),
        ],
        "the interface owns the type positions"
    );
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_INTERFACE_AND_VALUE_SAME_NAME,
            "I",
            1,
            true
        ),
        vec![
            range_of(SOURCES_INTERFACE_AND_VALUE_SAME_NAME, "I", 1),
            range_of(SOURCES_INTERFACE_AND_VALUE_SAME_NAME, "I", 3),
        ],
        "the const owns the value positions"
    );
    for occurrence in [2, 3] {
        assert_eq!(
            definition(
                &snapshot,
                URI,
                position_of(SOURCES_INTERFACE_AND_VALUE_SAME_NAME, "I", occurrence)
            ),
            Some(location(
                SOURCES_INTERFACE_AND_VALUE_SAME_NAME,
                "I",
                occurrence - 2
            )),
            "the use at #{occurrence} resolves its own space"
        );
    }
}

// ---------------------------------------------------------------------------
// Class expressions (guard: the parser used to degrade them into a run of
// statements plus a block, so a heritage token belonged to no class and the
// members were destructuring patterns)
//
// Probed against DevEco `26.0.0.821` `standardIndex.js` with the same
// read-only driver as the heritage section above
// (`/tmp/hapx-probe-f`, one document per shape):
//
// ```text
// class Base { b() {} }              interface Iface { x: number; }
// const C = class extends Base implements Iface { m() {} };
//   `Base`  (declaration or heritage) -> refs=[0:6, 2:24]   (one value set)
//   `Iface` (declaration or heritage) -> refs=[1:10, 2:40]  (one type set)
//
// const C = class Named { m() { return Named; } };  const D = Named;
//   `Named` / (name and body read) -> refs=[0:16, 0:37]
//   `Named` (the read outside) -> refs=[] and `Cannot find name`
//
// const C = class { m(a: number) { const x = a; return x; } };
//   `a` -> refs=[0:20, 0:43]      `x` -> refs=[0:39, 0:53]
// ```
//
// Disclosed residual (pinned, not asserted away): a class expression's member
// *name* has no occurrence set of its own. Members navigate through the
// document-symbol projection of a named declaration's [`Symbol::children`],
// and a class expression owns no symbol — so a caret on `m` in
// `const C = class { m() {} }` answers nothing, while the same caret in
// `class C { m() {} }` answers the member token. The reference answers the
// member token in both. Binding the expression's members somewhere reachable
// would have to invent an owner (a scope's `symbols` also feeds unqualified
// completion, a declaration's `children` also feeds the outline), which is a
// binder design change, not a parser one — so the gap is disclosed here.

const SOURCES_CLASS_EXPRESSION_HERITAGE: &str = concat!(
    "class Base { b() {} }\n",
    "interface Iface { x: number; }\n",
    "const C = class extends Base implements Iface { m() {} };\n",
);

const SOURCES_NAMED_CLASS_EXPRESSION: &str = concat!(
    "const C = class Named { m() { return Named; } };\n",
    "const D = Named;\n",
);

const SOURCES_CLASS_EXPRESSION_MEMBERS: &str =
    "const C = class { m(a: number) { const x = a; return x; } };\n";

const SOURCES_CLASS_EXPRESSION_SHADOW: &str = concat!(
    "function m() {}\n",
    "const C = class { m() { return m; } };\n",
);

const SOURCES_CLASS_EXPRESSION_MEMBER_NAME: &str = "const C = class { m() {} };\n";

const SOURCES_CLASS_DECLARATION_MEMBER_NAME: &str = "class C { m() {} }\n";

#[test]
fn a_class_expressions_heritage_binds_like_a_class_declarations() {
    let snapshot = snapshot_for(SOURCES_CLASS_EXPRESSION_HERITAGE);
    let base_set = vec![
        range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Base", 0),
        range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Base", 1),
    ];
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_CLASS_EXPRESSION_HERITAGE,
            "Base",
            1,
            true
        ),
        base_set,
        "the class expression's `extends` callee joins the base's value set"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Base", 1)
        ),
        Some(location(SOURCES_CLASS_EXPRESSION_HERITAGE, "Base", 0)),
        "the heritage token navigates to the value declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_CLASS_EXPRESSION_HERITAGE, "Base", 1),
        base_set,
        "rename rewrites the class expression's heritage token"
    );

    let interface_set = vec![
        range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Iface", 0),
        range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Iface", 1),
    ];
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_CLASS_EXPRESSION_HERITAGE,
            "Iface",
            1,
            true
        ),
        interface_set,
        "the class expression's `implements` clause joins the interface's set"
    );
    assert_eq!(
        highlights(&snapshot, SOURCES_CLASS_EXPRESSION_HERITAGE, "Iface", 1),
        vec![
            (
                range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Iface", 0),
                WRITE
            ),
            (
                range_of(SOURCES_CLASS_EXPRESSION_HERITAGE, "Iface", 1),
                // The `implements` callee reads the interface: one
                // syntax-role classifier answers `Reference` for it, so the
                // highlight is a read. It used to answer `Text` here — and only
                // here: the same clause in a *named* header (`class C extends
                // Base implements Iface`, `class Named extends …`) has always
                // been a read, because the classifier found no declared name to
                // compare the token against in an anonymous `class extends …`
                // header and fell back to `Text`. The convergence removed that
                // name-dependent difference; the reference set (`interface_set`
                // above) never had one.
                lsp_types::DocumentHighlightKind::READ
            ),
        ]
    );
}

#[test]
fn a_class_expressions_members_open_their_own_scopes() {
    let snapshot = snapshot_for(SOURCES_CLASS_EXPRESSION_MEMBERS);
    let parameter_set = vec![
        range_of(SOURCES_CLASS_EXPRESSION_MEMBERS, "a", 0),
        range_of(SOURCES_CLASS_EXPRESSION_MEMBERS, "a", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_EXPRESSION_MEMBERS, "a", 0, true),
        parameter_set,
        "a method parameter of a class expression binds in its body"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_EXPRESSION_MEMBERS, "a", 1)
        ),
        Some(location(SOURCES_CLASS_EXPRESSION_MEMBERS, "a", 0))
    );
    let local_set = vec![
        range_of(SOURCES_CLASS_EXPRESSION_MEMBERS, "x", 0),
        range_of(SOURCES_CLASS_EXPRESSION_MEMBERS, "x", 1),
    ];
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_EXPRESSION_MEMBERS, "x", 0, true),
        local_set,
        "a body local of a class expression's method binds there too"
    );
    assert_eq!(
        rename_ranges(&snapshot, SOURCES_CLASS_EXPRESSION_MEMBERS, "x", 1),
        local_set
    );
}

#[test]
fn a_named_class_expression_binds_its_name_inside_its_body_only() {
    let snapshot = snapshot_for(SOURCES_NAMED_CLASS_EXPRESSION);
    let inner_set = vec![
        range_of(SOURCES_NAMED_CLASS_EXPRESSION, "Named", 0),
        range_of(SOURCES_NAMED_CLASS_EXPRESSION, "Named", 1),
    ];
    for occurrence in [0, 1] {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_NAMED_CLASS_EXPRESSION,
                "Named",
                occurrence,
                true
            ),
            inner_set,
            "the name token and the body read are one occurrence set"
        );
    }
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_NAMED_CLASS_EXPRESSION, "Named", 1)
        ),
        Some(location(SOURCES_NAMED_CLASS_EXPRESSION, "Named", 0)),
        "the body read navigates to the class expression's own name"
    );

    // Outside the class body the name does not exist: the reference reports
    // `Cannot find name 'Named'.` and answers an empty occurrence set.
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_NAMED_CLASS_EXPRESSION, "Named", 2, true),
        Vec::new(),
        "the read after the class expression is not part of the name's set"
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_NAMED_CLASS_EXPRESSION, "Named", 2)
        ),
        None,
        "and it navigates nowhere"
    );
}

#[test]
fn a_class_expression_declares_no_member_name_in_the_enclosing_scope() {
    // The outer function owns both of its occurrences, and the member name
    // does not shadow it for a bare read: `return m` reads the *outer* `m`,
    // exactly as in `class C { m() { return m; } }` (probed; the reference
    // agrees on the read).
    let snapshot = snapshot_for(SOURCES_CLASS_EXPRESSION_SHADOW);
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_EXPRESSION_SHADOW, "m", 2)
        ),
        Some(location(SOURCES_CLASS_EXPRESSION_SHADOW, "m", 0)),
        "a bare read inside the method resolves the outer declaration"
    );
    // FLIPPED PIN (`R0-CLASSEXPR-MEMBER-OCCURRENCE`). The pin used to record
    // the disclosed residual: the *member name token* (occurrence ) resolved
    // to the outer binding too and joined its set. The reference keeps it in
    // the member's own set, and so does this layer now — r551 (probe
    // `/tmp/hapx-probe-b/probe2.js`, group `class_expr_collision`,
    // zero diagnostics): outer `m` -> `[1:10, 2:32]` (its declaration and the
    // method body's read), member `m` -> `[2:19]` alone.
    let outer_set = vec![
        range_of(SOURCES_CLASS_EXPRESSION_SHADOW, "m", 0),
        range_of(SOURCES_CLASS_EXPRESSION_SHADOW, "m", 2),
    ];
    for occurrence in [0, 2] {
        assert_eq!(
            reference_ranges(
                &snapshot,
                SOURCES_CLASS_EXPRESSION_SHADOW,
                "m",
                occurrence,
                true
            ),
            outer_set,
            "the outer set is its declaration and the body's read (r551: `1:10, 2:32`)"
        );
    }
    assert_eq!(
        reference_ranges(&snapshot, SOURCES_CLASS_EXPRESSION_SHADOW, "m", 1, true),
        vec![range_of(SOURCES_CLASS_EXPRESSION_SHADOW, "m", 1)],
        "and the member answers its own token alone (r551: `2:19`)"
    );
}

#[test]
fn a_class_expressions_member_name_has_its_own_occurrence_set() {
    // FLIPPED PIN (`R0-CLASSEXPR-MEMBER-OCCURRENCE`). The pin used to record
    // the gap in both directions: a member *name* answered nothing for a class
    // expression (no owning symbol carried it) while a class declaration's
    // answered itself. The expression's members are now indexed as a type body
    // beside the scope tree, so both spellings answer the member token — the
    // reference's answer in both (r551, groups `class_expr_member_use` and
    // `class_decl_member_use`: the member caret answers the member token, and
    // its definition is that token).
    let snapshot = snapshot_for(SOURCES_CLASS_EXPRESSION_MEMBER_NAME);
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_CLASS_EXPRESSION_MEMBER_NAME,
            "m",
            0,
            true
        ),
        vec![range_of(SOURCES_CLASS_EXPRESSION_MEMBER_NAME, "m", 0)]
    );
    assert_eq!(
        definition(
            &snapshot,
            URI,
            position_of(SOURCES_CLASS_EXPRESSION_MEMBER_NAME, "m", 0)
        ),
        Some(location(SOURCES_CLASS_EXPRESSION_MEMBER_NAME, "m", 0))
    );

    let snapshot = snapshot_for(SOURCES_CLASS_DECLARATION_MEMBER_NAME);
    assert_eq!(
        reference_ranges(
            &snapshot,
            SOURCES_CLASS_DECLARATION_MEMBER_NAME,
            "m",
            0,
            true
        ),
        vec![range_of(SOURCES_CLASS_DECLARATION_MEMBER_NAME, "m", 0)],
        "a declaration's member name still answers itself"
    );
}
