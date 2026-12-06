//! The outline and folding queries answer from the snapshot's parse cache
//!
//! Before this target existed, `documentSymbol` and `foldingRange` each ran
//! `crate::syntax::parse(doc.text())` per request: a second identical request
//! re-parsed the whole file, and `QueryKind::Parse` stayed at **0**, because
//! the counters live at the snapshot's parse entry (the `ParseCache`) which
//! those call sites bypassed. This file pins the fixed contract:
//!
//! * the first outline request records one `Parse` execution and no hit;
//! * a second identical outline request records **no** execution and one hit;
//! * a `foldingRange` over the same document is another hit;
//! * an edited document moves the cache key and re-parses (one execution);
//! * the answers keep their exact public projection, item by item.
//!
//! Coverage: success (nested declarations, expression members and callbacks;
//! two outline requests and one folding request), boundary (empty, single-line
//! and 4000-line documents; unchanged versus edited snapshot; a non-source
//! buffer the query parse entry cannot key), failure (broken source answers the
//! same recovered outline without a panic), and cleanup (the repeated answers
//! are identical and the counters do not drift beyond the expected hit).
//!
//! The counters are read straight off the snapshot, the same seam a report
//! reads; no production decision reads them.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::document_symbol::document_symbols;
use arkts_lsp::features::folding::folding_ranges;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::Document;
use lsp_types::{DocumentSymbol, FoldingRange};

/// A document under the canonical in-memory workspace.
const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// A second path for the non-source fallback (a configuration buffer).
const JSON5_URI: &str = "file:///workspace/project/entry/src/main/ets/page.json5";

/// Multi-line nested declarations: a namespace with a struct (decorated field,
/// `build` body and a nested call), a class with a method and a nested object
/// literal, an enum, an interface, a function with a block, and a merged
/// `var` pair (the outline selection rule). Enough nesting that a projection
/// pin catches a changed child order or a changed parent range.
const NESTED: &str = "\
import { helper } from './helper';

namespace Outer {
  export const limit: number = 1;

  export struct Widget {
    @State label: string = 'a';

    build() {
      Column() {
        Text(this.label)
      }
    }
  }

  export class Service {
    private count: number = 0;

    run(): number {
      const local = { nested: { deep: helper } };
      return local.nested.deep + this.count;
    }
  }
}

export enum Mode {
  Fast,
  Slow,
}

export interface Shape {
  width: number;
  height: number;
}

function free(first: number): number {
  if (first > 0) {
    return first;
  }
  return 0;
}

var merged = 1;
var merged = 2;
";

/// Recoverable source: the parser reports errors and still yields the partial
/// items, so the outline is a real (partial) answer rather than a panic.
const BROKEN: &str = "\
struct Broken {
  build() {
    const x = ;
  }
";

/// A configuration buffer: no source parse config exists for it, so the
/// snapshot's query parse entry cannot key it and the historical direct parse
/// stays the answer (deliberately uncounted; see `analysis::query`).
const JSON5: &str = "\
{
  module: {
    name: 'entry',
    targets: [
      { name: 'default' }
    ]
  }
}
";

/// Reference outline shapes that are not ordinary binder declarations:
/// imports and re-exports, object members, callbacks, an assigned arrow, a
/// class constructor/method and an ArkUI struct constructor/method.
const REFERENCE_SHAPES: &str = concat!(
    "import { helper as imported } from './helper';\n",
    "export { imported as reexported };\n",
    "const settings = {\n",
    "  first: helper,\n",
    "  nested: { second: 2 },\n",
    "};\n",
    "let handler;\n",
    "handler = (value) => {\n",
    "  const assignedLocal = value;\n",
    "};\n",
    "const actions = { onCommit: () => { const propertyLocal = 1; } };\n",
    "class Service {\n",
    "  constructor() {}\n",
    "  run() {\n",
    "    const local = 1;\n",
    "    return local;\n",
    "  }\n",
    "}\n",
    "struct Panel {\n",
    "  build() {\n",
    "    Button('x').onClick(() => {});\n",
    "  }\n",
    "}\n",
    "export default callback('inside;string');\n",
);

const SYNTAX_FACT_RECOVERY_SHAPES: &str = "\
function constructor() {}\n\
try {\n\
  throw new Error('x');\n\
} catch ({ message: detail, code, nested: { reason }, list: [first, ...rest] }) {}\n\
const base = {};\n\
const merged = { ...base, own: 2 };\n\
";

// ------------------------------------------------------------------ fixture

/// A synthetic project rooted at the canonical in-memory workspace: the test
/// needs no fixture on disk and no harness helper, so it constructs the model
/// itself (the same shape `features::folding`'s unit test uses).
fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "outline-cache".to_string(),
    })
}

fn snapshot_at(uri: &str, source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(uri, 1, source));
    host.snapshot()
}

fn snapshot(source: &str) -> AnalysisSnapshot {
    snapshot_at(URI, source)
}

/// The `Parse` counters as the report sees them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParseStat {
    executions: usize,
    hits: usize,
}

fn parse_stat(snapshot: &AnalysisSnapshot) -> ParseStat {
    ParseStat {
        executions: snapshot.query_executions(QueryKind::Parse),
        hits: snapshot.query_hits(QueryKind::Parse),
    }
}

// --------------------------------------------------------------- projections

/// One line per outline entry, depth-first: depth, name, kind, detail and both
/// ranges. This is the projection whose exact value is pinned below; it is the
/// same data the protocol serialises, reduced to what the outline contract is
/// about.
fn project_outline(symbols: Option<&[DocumentSymbol]>) -> Vec<String> {
    fn walk(out: &mut Vec<String>, symbol: &DocumentSymbol, depth: usize) {
        let range = symbol.range;
        let selection = symbol.selection_range;
        out.push(format!(
            "{}|{}|{:?}|{}|{}:{}-{}:{}|{}:{}-{}:{}",
            depth,
            symbol.name,
            symbol.kind,
            symbol.detail.as_deref().unwrap_or(""),
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character,
            selection.start.line,
            selection.start.character,
            selection.end.line,
            selection.end.character,
        ));
        for child in symbol.children.iter().flatten() {
            walk(out, child, depth + 1);
        }
    }
    let Some(symbols) = symbols else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(symbols.len());
    for symbol in symbols {
        walk(&mut out, symbol, 0);
    }
    out
}

fn find_symbol<'a>(symbols: &'a [DocumentSymbol], name: &str) -> Option<&'a DocumentSymbol> {
    for symbol in symbols {
        if symbol.name == name {
            return Some(symbol);
        }
        if let Some(found) = find_symbol(symbol.children.as_deref().unwrap_or_default(), name) {
            return Some(found);
        }
    }
    None
}

fn assert_selection_tree(tree: &[DocumentSymbol]) {
    fn point(position: lsp_types::Position) -> (u32, u32) {
        (position.line, position.character)
    }

    fn walk(symbol: &DocumentSymbol, parent: lsp_types::Range) {
        let range = (point(symbol.range.start), point(symbol.range.end));
        let selection = (
            point(symbol.selection_range.start),
            point(symbol.selection_range.end),
        );
        let outer = (point(parent.start), point(parent.end));
        assert!(
            range.0 <= selection.0 && selection.1 <= range.1,
            "{}: selection {:?} outside range {:?}",
            symbol.name,
            symbol.selection_range,
            symbol.range
        );
        assert!(
            outer.0 <= range.0 && range.1 <= outer.1,
            "{}: child range {:?} outside parent {:?}",
            symbol.name,
            symbol.range,
            parent
        );
        for child in symbol.children.iter().flatten() {
            walk(child, symbol.range);
        }
    }

    for symbol in tree {
        walk(symbol, symbol.range);
    }
}

/// One line per fold: `start_line:start_char-end_line:end_char`.
fn project_folds(ranges: &[FoldingRange]) -> Vec<String> {
    ranges
        .iter()
        .map(|range| {
            format!(
                "{}:{}-{}:{}",
                range.start_line,
                range.start_character.unwrap_or(0),
                range.end_line,
                range.end_character.unwrap_or(0),
            )
        })
        .collect()
}

/// The outline of `uri` as [`project_outline`] lines.
fn outline_lines(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<String> {
    project_outline(document_symbols(snapshot, uri).as_deref())
}

/// The folds of `uri` as [`project_folds`] lines.
fn fold_lines(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<String> {
    project_folds(&folding_ranges(snapshot, uri))
}

// -------------------------------------------------------------- the contract

/// The issue's acceptance measurement: two identical outline requests and one
/// folding request over one document. The parse runs once and is a hit twice;
/// the printed line is the measurement the issue asks for.
#[test]
fn a_second_outline_and_a_fold_are_served_from_the_parse_cache() {
    let snapshot = snapshot(NESTED);
    let start = parse_stat(&snapshot);
    let first = document_symbols(&snapshot, URI).expect("the nested corpus has an outline");
    let after_symbol1 = parse_stat(&snapshot);
    let second = document_symbols(&snapshot, URI).expect("the second outline request answers too");
    let after_symbol2 = parse_stat(&snapshot);
    let folds = folding_ranges(&snapshot, URI);
    let after_folding = parse_stat(&snapshot);
    println!(
        "lines={} symbols={} | Parse executions: start={} after_symbol1={} after_symbol2={} \
         after_folding={} | Parse hits: start={} after_symbol1={} after_symbol2={} \
         after_folding={} | folds={}",
        NESTED.lines().count(),
        first.len(),
        start.executions,
        after_symbol1.executions,
        after_symbol2.executions,
        after_folding.executions,
        start.hits,
        after_symbol1.hits,
        after_symbol2.hits,
        after_folding.hits,
        folds.len(),
    );

    assert_eq!(
        start,
        ParseStat {
            executions: 0,
            hits: 0
        }
    );
    // The defining assertion first: two identical requests parse once and the
    // second is a hit. A regression to a direct `syntax::parse` records no
    // execution at all here and fails on this line.
    assert_eq!(
        after_symbol2,
        ParseStat {
            executions: 1,
            hits: 1
        },
        "two identical outline requests must parse once and hit once"
    );
    assert_eq!(
        after_symbol1,
        ParseStat {
            executions: 1,
            hits: 0
        },
        "the first outline parses once and is served by no cache yet"
    );
    assert_eq!(
        after_folding,
        ParseStat {
            executions: 1,
            hits: 2
        },
        "foldingRange over the same document is a parse hit"
    );

    assert_eq!(first, second, "the repeat answers the identical outline");
    assert_eq!(
        fold_lines(&snapshot, URI),
        project_folds(&folds),
        "the repeat answers the identical folds"
    );
}

/// The cached answers keep the complete public outline and fold projection.
#[test]
fn the_cached_answers_keep_their_exact_projection() {
    let nested = snapshot(NESTED);
    assert_eq!(
        outline_lines(&nested, URI),
        NESTED_OUTLINE
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>(),
        "the nested corpus outline must not change"
    );
    assert_eq!(
        fold_lines(&nested, URI),
        NESTED_FOLDS
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>(),
        "the nested corpus folds must not change"
    );

    let broken = snapshot(BROKEN);
    assert_eq!(
        outline_lines(&broken, URI),
        BROKEN_OUTLINE
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>(),
        "parse errors still yield the same recovered outline"
    );
    assert_eq!(
        fold_lines(&broken, URI),
        BROKEN_FOLDS
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>(),
        "parse errors still yield the same folds"
    );
    // Failure path: neither query panics, and the counters still show the one
    // parse the recovered outline performed (folding hit it).
    assert_eq!(
        parse_stat(&broken),
        ParseStat {
            executions: 1,
            hits: 1
        }
    );
}

#[test]
fn the_public_outline_includes_reference_expression_members() {
    let snapshot = snapshot(REFERENCE_SHAPES);
    let tree = document_symbols(&snapshot, URI).expect("the reference shapes have an outline");

    for name in ["imported", "reexported", "settings", "handler", "actions"] {
        assert!(
            tree.iter().any(|symbol| symbol.name == name),
            "missing top-level {name}: {:?}",
            tree.iter().map(|symbol| &symbol.name).collect::<Vec<_>>()
        );
    }
    assert_eq!(
        find_symbol(&tree, "imported").and_then(|symbol| symbol.detail.as_deref()),
        Some("variable")
    );
    assert_eq!(
        find_symbol(&tree, "reexported").and_then(|symbol| symbol.detail.as_deref()),
        Some("variable")
    );

    let settings = find_symbol(&tree, "settings").expect("object declaration");
    assert!(
        settings
            .children
            .iter()
            .flatten()
            .any(|symbol| symbol.name == "first" && symbol.kind == lsp_types::SymbolKind::FIELD)
    );
    let nested = find_symbol(settings.children.as_deref().unwrap_or_default(), "nested")
        .expect("nested object property");
    assert!(
        nested
            .children
            .iter()
            .flatten()
            .any(|symbol| symbol.name == "second")
    );

    let assigned = tree
        .iter()
        .find(|symbol| symbol.name == "handler" && symbol.detail.as_deref() == Some("function"))
        .expect("the assigned arrow callback");
    assert!(
        find_symbol(
            assigned.children.as_deref().unwrap_or_default(),
            "assignedLocal"
        )
        .is_some()
    );

    let actions = find_symbol(&tree, "actions").expect("property-arrow declaration");
    let commit = find_symbol(actions.children.as_deref().unwrap_or_default(), "onCommit")
        .expect("property-held arrow");
    assert_eq!(commit.kind, lsp_types::SymbolKind::METHOD);
    assert!(
        find_symbol(
            commit.children.as_deref().unwrap_or_default(),
            "propertyLocal"
        )
        .is_some()
    );

    let service = find_symbol(&tree, "Service").expect("class");
    assert_eq!(service.kind, lsp_types::SymbolKind::CLASS);
    let constructor = find_symbol(
        service.children.as_deref().unwrap_or_default(),
        "constructor",
    )
    .expect("explicit class constructor");
    assert_eq!(constructor.kind, lsp_types::SymbolKind::VARIABLE);
    let run =
        find_symbol(service.children.as_deref().unwrap_or_default(), "run").expect("class method");
    assert_eq!(run.kind, lsp_types::SymbolKind::METHOD);
    assert!(find_symbol(run.children.as_deref().unwrap_or_default(), "local").is_some());

    let panel = find_symbol(&tree, "Panel").expect("struct");
    assert_eq!(panel.kind, lsp_types::SymbolKind::STRUCT);
    assert_eq!(
        find_symbol(panel.children.as_deref().unwrap_or_default(), "constructor")
            .expect("implicit struct constructor")
            .kind,
        lsp_types::SymbolKind::VARIABLE
    );
    let build =
        find_symbol(panel.children.as_deref().unwrap_or_default(), "build").expect("struct method");
    assert_eq!(build.kind, lsp_types::SymbolKind::METHOD);
    assert_eq!(
        find_symbol(
            build.children.as_deref().unwrap_or_default(),
            "onClick() callback"
        )
        .expect("call callback")
        .kind,
        lsp_types::SymbolKind::FUNCTION
    );

    let default = tree
        .iter()
        .find(|symbol| symbol.name == "default")
        .expect("default export");
    assert_eq!(default.kind, lsp_types::SymbolKind::VARIABLE);
    assert_eq!(default.range.end, default.selection_range.end);

    assert_selection_tree(&tree);
}

#[test]
fn outline_uses_declaration_shapes_for_constructor_catch_and_spread() {
    let snapshot = snapshot(SYNTAX_FACT_RECOVERY_SHAPES);
    let tree = document_symbols(&snapshot, URI).expect("the recovery shapes have an outline");

    let constructor = find_symbol(&tree, "constructor").expect("top-level function");
    assert_eq!(constructor.kind, lsp_types::SymbolKind::FUNCTION);
    assert_eq!(constructor.detail.as_deref(), Some("function"));

    for name in ["detail", "code", "reason", "first", "rest"] {
        assert!(
            find_symbol(&tree, name).is_some(),
            "missing catch binding leaf {name}: {:?}",
            project_outline(Some(&tree))
        );
    }
    for name in ["message", "list"] {
        assert!(
            find_symbol(&tree, name).is_none(),
            "catch property key {name} was exposed as a binding"
        );
    }

    let merged = find_symbol(&tree, "merged").expect("object declaration");
    let children = merged.children.as_deref().unwrap_or_default();
    assert!(
        find_symbol(children, "own").is_some(),
        "the literal's own property is missing"
    );
    assert!(
        find_symbol(children, "base").is_none(),
        "the spread operand was projected as an object property"
    );
    assert_selection_tree(&tree);
}

/// Empty and single-line documents are boundaries of both projections: the
/// parse still runs (and is cached), but there is nothing to outline or fold.
#[test]
fn empty_and_single_line_documents_answer_without_panicking() {
    let empty = snapshot("");
    assert_eq!(document_symbols(&empty, URI), None);
    assert!(folding_ranges(&empty, URI).is_empty());
    assert_eq!(
        parse_stat(&empty),
        ParseStat {
            executions: 1,
            hits: 1
        },
        "the empty document still takes the cached parse entry once"
    );

    let single = snapshot("const only = 1;\n");
    let outline = outline_lines(&single, URI);
    assert_eq!(outline.len(), 1, "one declaration: {outline:?}");
    assert!(single_source_symbol(&outline, "only"));
    assert!(folding_ranges(&single, URI).is_empty(), "no span fold");
    assert_eq!(
        parse_stat(&single),
        ParseStat {
            executions: 1,
            hits: 1
        }
    );
}

fn single_source_symbol(outline: &[String], name: &str) -> bool {
    outline
        .iter()
        .any(|line| line.split('|').nth(1) == Some(name))
}

/// A 4000-line document: the scale the issue measured. The first outline must
/// parse once, the second must not parse at all, and folding must reuse the
/// same parse; the 1000 nested brace groups make the fold answer non-trivial.
#[test]
fn a_4000_line_document_parses_once_for_three_requests() {
    let source = huge_source();
    assert_eq!(source.lines().count(), 4000);
    let snapshot = snapshot(&source);

    let first = document_symbols(&snapshot, URI).expect("the huge corpus has an outline");
    assert_eq!(first.len(), 1000, "one struct per 4-line unit");
    assert_eq!(
        parse_stat(&snapshot),
        ParseStat {
            executions: 1,
            hits: 0
        }
    );

    let second = document_symbols(&snapshot, URI).expect("the repeat answers too");
    assert_eq!(second, first);
    assert_eq!(
        parse_stat(&snapshot),
        ParseStat {
            executions: 1,
            hits: 1
        },
        "the second outline must be a parse hit, not a re-parse"
    );

    let folds = folding_ranges(&snapshot, URI);
    assert_eq!(folds.len(), 1000, "one multi-line struct body per unit");
    assert_eq!(
        parse_stat(&snapshot),
        ParseStat {
            executions: 1,
            hits: 2
        },
        "folding reuses the outline's parse"
    );
}

fn huge_source() -> String {
    let mut source = String::with_capacity(4000 * 40);
    for index in 0..1000 {
        source.push_str(&format!(
            "struct S{index} {{\n  a{index}: number = {index};\n  b{index}: string = '';\n}}\n"
        ));
    }
    source
}

/// An edit is a new file revision and therefore a new cache key: the next
/// outline re-parses (one execution) instead of answering the old parse, and a
/// repeat of *that* request is a hit again.
#[test]
fn an_edited_document_is_reparsed_under_the_new_revision() {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(
        URI,
        1,
        "struct Before {\n  value: number = 1;\n}\n",
    ));
    let before = host.snapshot();
    let first = document_symbols(&before, URI).expect("the first revision outlines");
    assert_eq!(
        parse_stat(&before),
        ParseStat {
            executions: 1,
            hits: 0
        }
    );

    host.change(
        URI,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "struct After {\n  value: number = 2;\n}\n".to_string(),
        }],
    )
    .expect("the full replacement applies to the open document");
    let after = host.snapshot();
    let second = document_symbols(&after, URI).expect("the edited revision outlines");
    assert_ne!(first, second, "the edit really changed the outline");
    assert_eq!(
        parse_stat(&after),
        ParseStat {
            executions: 1,
            hits: 0
        },
        "a new revision is a fresh key: it must re-parse, not serve the old parse"
    );
    let repeat = document_symbols(&after, URI).expect("the repeat answers");
    assert_eq!(repeat, second);
    assert_eq!(
        parse_stat(&after),
        ParseStat {
            executions: 1,
            hits: 1
        },
        "the repeat of the edited revision is a hit again"
    );
}

/// A non-source buffer has no source parse config, so the snapshot's query
/// parse entry refuses it. Both queries keep their historical direct-parse
/// answer (and the counters stay at zero: that parse is deliberately not
/// attributed to the cache seam).
#[test]
fn a_non_source_buffer_keeps_its_direct_parse_answer() {
    let snapshot = snapshot_at(JSON5_URI, JSON5);
    assert_eq!(
        outline_lines(&snapshot, JSON5_URI),
        JSON5_OUTLINE
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        fold_lines(&snapshot, JSON5_URI),
        JSON5_FOLDS
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        parse_stat(&snapshot),
        ParseStat {
            executions: 0,
            hits: 0
        },
        "the non-source fallback is direct parse, so the cache seam records nothing"
    );
}

// ------------------------------------------------------------------- goldens

/// `NESTED`'s outline in the reference-compatible public projection.
const NESTED_OUTLINE: &[&str] = &[
    "0|helper|Variable|variable|0:0-0:34|0:9-0:15",
    "0|Outer|Namespace|namespace|2:0-23:1|2:10-2:15",
    "1|limit|Variable|variable|3:2-3:33|3:15-3:20",
    "1|Widget|Struct|struct|3:33-13:3|5:16-5:22",
    "2|constructor|Variable|variable|3:33-3:33|3:33-3:33",
    "2|label|Field|field|6:4-6:31|6:11-6:16",
    "2|build|Method|method|8:4-12:5|8:4-8:9",
    "1|Service|Class|class|15:2-22:3|15:15-15:22",
    "2|count|Field|field|16:4-16:30|16:12-16:17",
    "2|run|Method|method|18:4-21:5|18:4-18:7",
    "3|nested|Field|field|19:22-19:46|19:22-19:28",
    "4|deep|Field|field|19:32-19:44|19:32-19:36",
    "0|Mode|Enum|enum|25:0-28:1|25:12-25:16",
    "1|Fast|EnumMember|enum member|26:2-26:6|26:2-26:6",
    "1|Slow|EnumMember|enum member|27:2-27:6|27:2-27:6",
    "0|Shape|Interface|interface|30:0-33:1|30:17-30:22",
    "1|width|Field|field|31:2-31:16|31:2-31:7",
    "1|height|Field|field|32:2-32:17|32:2-32:8",
    "0|free|Function|function|35:0-40:1|35:9-35:13",
    "0|merged|Variable|variable|42:4-42:14|42:4-42:10",
    "0|merged|Variable|variable|43:4-43:14|43:4-43:10",
];

/// `NESTED`'s folds, recorded from `origin/main` before the cache change.
const NESTED_FOLDS: &[&str] = &[
    "2:16-23:1",
    "5:23-13:3",
    "8:12-12:5",
    "9:15-11:7",
    "15:23-22:3",
    "18:18-21:5",
    "25:17-28:1",
    "30:23-33:1",
    "35:37-40:1",
    "36:17-38:3",
];

/// `BROKEN`'s recovered outline.
const BROKEN_OUTLINE: &[&str] = &[
    "0|Broken|Struct|struct|0:0-4:0|0:7-0:13",
    "1|constructor|Variable|variable|0:0-0:0|0:0-0:0",
    "1|build|Method|method|1:2-3:3|1:2-1:7",
    "2|x|Variable|variable|2:10-2:13|2:10-2:11",
];

/// `BROKEN`'s folds, recorded from `origin/main`.
const BROKEN_FOLDS: &[&str] = &["1:10-3:3"];

/// `JSON5`'s outline (empty: JSON5 has no ArkTS items), recorded from
/// `origin/main`.
const JSON5_OUTLINE: &[&str] = &[];

/// `JSON5`'s folds, recorded from `origin/main`.
const JSON5_FOLDS: &[&str] = &["0:0-7:1", "1:10-6:3"];
