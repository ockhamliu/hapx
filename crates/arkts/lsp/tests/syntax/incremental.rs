//! safe single-top-level-item incremental reparse.
//!
//! The syntax layer reparses **one** top-level item when an edit is provably
//! contained in it, and splices the result into the previous lossless CST; every
//! other subtree is reused. Anything it cannot prove is a whole-file parse. This
//! file is the evidence for that claim, and it is evidence in four independent
//! directions:
//!
//! 1. **The decision.** [`CASES`] is a table of edits over multi-item ArkTS
//!    sources. Each row names the outcome the rule must produce — an
//!    [`ReparseDecision::Incremental`] with the item's kind, or a
//!    [`FallbackReason`] — and the rows exercise ten of the sixteen reasons the
//!    rule names: a brace, a string, a template, a regular expression, a
//!    comment, an item-boundary change, a non-reparseable item, an item that
//!    already carried a recovery error, an edit that introduces one, and an edit
//!    that names no range of the source at all. [`ROW_LESS_REASONS`] names the
//!    other six with the reason each has no row, and
//!    [`every_named_fallback_trigger_is_either_exercised_or_explained`] requires
//!    those two lists together to be exactly [`FallbackReason::ALL`], so the
//!    corpus states what it covers rather than implying it covers everything.
//! 2. **Equivalence.** Every row, hit or fallback, is compared against an
//!    **independent** whole-file parse of the same new text: the reconstructed
//!    source, the full node and token run with every range, the syntax errors,
//!    the outline items and the fold ranges. A splice that reused a stale node,
//!    shifted a range by the wrong delta, or lost a fold would fail here even
//!    though the tree still looked plausible.
//! 3. **The pipeline.** The later tests drive real `didOpen`/`didChange` batches
//!    through an [`AnalysisHost`] and read the parse back out of a snapshot, so
//!    the caller really is a thin one and the counters really are the session's.
//! 4. **Reuse and measurement.** One test pins that a hit really does share the
//!    untouched subtrees — the point of splicing — and one pins that the
//!    performance baseline is a *count*, never a clock.
//!
//! # What is deliberately *not* asserted here
//!
//! No test in this file asserts a wall-clock time, and none may be added. The
//! performance baseline is
//! [`the_batch_baseline_is_a_work_measurement_not_a_timing_gate`], which pins
//! the *deterministic* quantity — how much of the tree one hit rebuilds — and
//! prints the timings as information, the convention
//! `tests/performance/memory_baseline.rs` established.
//!
//! A note on the corpus: the pre-existing
//! `syntax::tree::strip_quotes_unconditional` slices the last byte off a string
//! token, so an **unterminated** literal whose last character is multi-byte
//! (`from 'ab<emoji>`) panics inside the plain whole-file parse. That defect is
//! untouched by this issue and lives outside it; this corpus therefore keeps
//! multi-byte characters out of unterminated literals, and every fixture it
//! parses is asserted clean before its row runs.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::ParsedFile;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::incremental::{
    FallbackReason, IncrementalCounters, ReparseDecision, reparse_after_edit,
};
use arkts_lsp::syntax::{
    GreenElement, GreenNode, ParseConfig, ParseOutput, SyntaxKind, parse_with_config,
};
use arkts_lsp::text::{ByteEdit, Document, TextPosition, TextRange, path_to_uri};

use arkts_lsp_test_support::replay::lsp_range;
use arkts_lsp_test_support::snapshot::{DEFAULT_DIGEST, empty_project};

/// The document every pipeline test edits.
const PIPELINE_PATH: &str = "/workspace/project/entry/src/main/ets/pages/Index.ets";

/// The source [`PIPELINE_PATH`] holds: three top-level items, so an edit is
/// provably inside one of several siblings rather than the only item in the file.
const PIPELINE_SOURCE: &str = "\
function first(input: number): number {
  let doubled = input * 2;
  return doubled;
}

class Holder {
  private value: number = 0;

  bump(by: number): void {
    this.value += by;
  }
}

function last(): void {}
";

// ------------------------------------------------------------------ helpers

/// Every node and token of `root` with its **absolute** byte range, in document
/// order.
///
/// A range walk is what makes the equivalence claim about *positions*, not just
/// about shape: node ranges are never stored, they are a running cursor over
/// sibling lengths, so a tree can carry the right kinds and the wrong offsets.
/// The cursor advances over a node child by that node's own text length — the
/// same arithmetic [`GreenNode::tokens`] does — so a node followed by a sibling
/// reports the sibling's true offset instead of repeating the node's start.
/// Comparing this string catches that; comparing the tree alone would not.
fn range_walk(node: &GreenNode, start: TextPosition, depth: usize, out: &mut String) {
    let mut offset = start;
    out.push_str(&format!("[{depth}] node {:?} at {offset:?}\n", node.kind()));
    for child in node.children() {
        match child {
            GreenElement::Node(child) => {
                range_walk(&child, offset, depth + 1, out);
                offset += child.text_len();
            }
            GreenElement::Token(token) => {
                let end = offset + token.text_len();
                out.push_str(&format!(
                    "[{depth}] token {:?} {:?} at {offset:?}..{end:?}\n",
                    token.kind(),
                    token.text()
                ));
                offset = end;
            }
        }
    }
}

/// Everything a caller of a parse can observe: the source it reconstructs, the
/// full node and token run with every range, the errors, the outline and the
/// folds.
fn observable(output: &ParseOutput) -> String {
    let mut out = String::new();
    range_walk(&output.green, TextPosition::from(0), 0, &mut out);
    out.push_str(&format!("errors={:?}\n", output.errors));
    out.push_str(&format!("folds={:?}\n", output.module.folds));
    out.push_str(&format!("items={:?}\n", output.module.items));
    out
}

/// Assert that `output` is the parse of `text` — the answer an independent
/// whole-file parse produces, compared field by field.
fn assert_equals_full_parse(output: &ParseOutput, text: &str, what: &str) {
    let full = parse_with_config(text, config());
    assert_eq!(
        output.green.text(),
        text,
        "{what}: the tree must reconstruct the new source exactly (lossless CST)"
    );
    assert_eq!(
        output.errors, full.errors,
        "{what}: syntax errors must match an independent whole-file parse"
    );
    assert_eq!(
        output.module, full.module,
        "{what}: outline items and fold ranges must match an independent whole-file parse"
    );
    assert_eq!(
        observable(output),
        observable(&full),
        "{what}: every node and token range must match an independent whole-file parse"
    );
}

fn config() -> ParseConfig {
    ParseConfig::arkts()
}

/// One byte range as the [`TextRange`] this crate addresses text with.
fn byte_range(start: usize, end: usize) -> TextRange {
    TextRange::new(
        TextPosition::from(u32::try_from(start).expect("a fixture offset is a u32")),
        TextPosition::from(u32::try_from(end).expect("a fixture offset is a u32")),
    )
}

/// Where an edit sits: the `nth` occurrence of `anchor` in the source, plus an
/// offset into it.
struct Edit {
    anchor: &'static str,
    nth: usize,
    /// The byte range this row names, relative to the anchor.
    span: Span,
    insert: &'static str,
}

/// How a row derives its byte range from the anchor it names.
#[derive(Clone, Copy)]
enum Span {
    /// `offset` bytes into the anchor, `remove` bytes long. Every row whose edit
    /// really is a range of its fixture uses this.
    Sliced { offset: usize, remove: usize },
    /// The same range, then moved by `start_skew` and `end_skew` bytes. This is
    /// how a row names a range the rule has to refuse *before* it can apply the
    /// edit — one that leaves the source, or one that splits a character — which
    /// no [`Span::Sliced`] row can express.
    Skewed {
        offset: usize,
        remove: usize,
        start_skew: isize,
        end_skew: isize,
    },
}

impl Edit {
    /// Replace the whole `needle` (its `nth` occurrence).
    const fn replace(needle: &'static str, nth: usize, insert: &'static str) -> Edit {
        Edit {
            anchor: needle,
            nth,
            span: Span::Sliced {
                offset: 0,
                remove: needle.len(),
            },
            insert,
        }
    }

    /// Replace exactly `remove` bytes `offset` into the `nth` `anchor`.
    const fn slice(
        anchor: &'static str,
        nth: usize,
        offset: usize,
        remove: usize,
        insert: &'static str,
    ) -> Edit {
        Edit {
            anchor,
            nth,
            span: Span::Sliced { offset, remove },
            insert,
        }
    }

    /// Insert `insert` at `offset` into the `nth` `anchor`.
    const fn insert_at(
        anchor: &'static str,
        nth: usize,
        offset: usize,
        insert: &'static str,
    ) -> Edit {
        Edit {
            anchor,
            nth,
            span: Span::Sliced { offset, remove: 0 },
            insert,
        }
    }

    /// A range the rule must refuse before it slices: `offset`/`remove` name a
    /// range of the `nth` `anchor` and `start_skew`/`end_skew` move its ends, so
    /// the row can leave the fixture (an offset past its end) or split a
    /// character (an offset inside a multi-byte one).
    const fn unapplicable(
        anchor: &'static str,
        nth: usize,
        offset: usize,
        remove: usize,
        insert: &'static str,
        start_skew: isize,
        end_skew: isize,
    ) -> Edit {
        Edit {
            anchor,
            nth,
            span: Span::Skewed {
                offset,
                remove,
                start_skew,
                end_skew,
            },
            insert,
        }
    }

    /// The byte range and replacement text this edit names over `source`.
    ///
    /// A [`Span::Sliced`] row's ends are required to be UTF-8 character
    /// boundaries of `source`, because a range that is not one cannot be applied
    /// to a `&str` at all: a fixture that drifts into one should say so here
    /// rather than inside the parser. A [`Span::Skewed`] row is the deliberate
    /// exception — its range is not a range of `source` — so it has no new text:
    /// the whole-file answer the rule owes it is a parse of `source` itself.
    fn resolve(&self, source: &str) -> (ByteEdit, String) {
        let at = locate(source, self.anchor, self.nth);
        let (start, end) = match self.span {
            Span::Sliced { offset, remove } => (at + offset, at + offset + remove),
            Span::Skewed {
                offset,
                remove,
                start_skew,
                end_skew,
            } => (
                shift(at + offset, start_skew),
                shift(at + offset + remove, end_skew),
            ),
        };
        let applicable = start <= end
            && end <= source.len()
            && source.is_char_boundary(start)
            && source.is_char_boundary(end);
        if let Span::Sliced { offset, remove } = self.span {
            assert!(
                applicable,
                "row anchor {:?} offset {} remove {} is not an applicable range of the fixture; \
                 an unapplicable row must be built with Edit::unapplicable",
                self.anchor, offset, remove
            );
        }
        let edit = ByteEdit::new(byte_range(start, end), self.insert.to_string());
        if applicable {
            let new_text = format!("{}{}{}", &source[..start], self.insert, &source[end..]);
            (edit, new_text)
        } else {
            (edit, source.to_string())
        }
    }
}

/// `value` moved by `skew` bytes, panicking only when a fixture names an offset
/// outside `isize` (which no fixture text is).
fn shift(value: usize, skew: isize) -> usize {
    let moved = isize::try_from(value).expect("a fixture offset fits in isize") + skew;
    usize::try_from(moved).expect("a fixture skew stays a usize offset")
}

/// The byte offset of the `nth` occurrence of `needle`, panicking when the
/// fixture and its table have drifted apart.
fn locate(source: &str, needle: &str, nth: usize) -> usize {
    let mut from = 0;
    let mut found = 0;
    for _ in 0..=nth {
        let at = source
            .get(from..)
            .and_then(|rest| rest.find(needle))
            .map(|at| from + at)
            .unwrap_or_else(|| panic!("the fixture no longer contains {needle:?} #{nth}"));
        found = at;
        from = at + needle.len();
    }
    found
}

/// What the rule must decide for one row.
#[derive(Debug, Clone, Copy)]
enum Expected {
    Hit(SyntaxKind),
    Fallback(FallbackReason),
}

/// One row: an edit over a fixture, and the outcome the rule owes it.
struct Case {
    name: &'static str,
    source: &'static str,
    edit: Edit,
    expected: Expected,
    /// Whether the source must itself parse without diagnostics. Every row but
    /// the one deliberately-damaged fixture says yes, so a fallback reason in a
    /// row means the reason under test and not an accident in the fixture.
    clean: bool,
}

impl Case {
    const fn hit(name: &'static str, source: &'static str, edit: Edit, kind: SyntaxKind) -> Case {
        Case {
            name,
            source,
            edit,
            expected: Expected::Hit(kind),
            clean: true,
        }
    }

    const fn fall(
        name: &'static str,
        source: &'static str,
        edit: Edit,
        reason: FallbackReason,
    ) -> Case {
        Case {
            name,
            source,
            edit,
            expected: Expected::Fallback(reason),
            clean: true,
        }
    }

    const fn damaged(
        name: &'static str,
        source: &'static str,
        edit: Edit,
        reason: FallbackReason,
    ) -> Case {
        Case {
            name,
            source,
            edit,
            expected: Expected::Fallback(reason),
            clean: false,
        }
    }
}

// ------------------------------------------------------------------ fixtures

/// One file with **every** kind of top-level item the rule reparses, so each
/// row's edit is provably inside one of several siblings rather than the only
/// item in the file.
const ITEMS: &str = "\
const LIMIT = 10;

export function compute(input: number): number {
  let doubled = input * 2;
  return doubled;
}

class Holder {
  private value: number = 0;

  bump(by: number): void {
    this.value += by;
  }
}

interface Shape {
  width: number;
  height: number;
}

namespace Geometry {
  export function area(shape: Shape): number {
    return shape.width * shape.height;
  }
}

struct Point {
  x: number;
  y: number;
}

enum Color {
  Red,
  Green,
  Blue,
}

function last(): void {}
";

/// A file whose bodies hold every lexically sensitive shape: strings, templates,
/// regular expressions, a line comment and a block comment.
const LEXICAL: &str = "\
function lex(): string {
  const plain = 'a';
  const templ = `x${1 + 2}y`;
  const quoted = \"double\";
  const rx = /ab+c/g;
  const ratio = plain.length / 2;
  // a line comment here
  /* a block
     comment here */
  return templ + quoted + rx.source + ratio;
}

function tail(): void {}
";

/// Multi-byte characters immediately before and after the edit, so a byte
/// versus UTF-16 mix-up has somewhere to hide: a two-byte character inside an
/// identifier (editable), inside a string (not), and a surrogate pair (four
/// bytes, one UTF-16 unit).
const WIDE: &str = "\
function wide(name: string): string {
  const café = 'hello';
  const greeting = 'héllo';
  const wave = '\u{1F680}';
  return café + greeting + wave + name;
}

function tail(): void {}
";

/// Decorated declarations: the decorators are part of the item node, so an edit
/// in the body must still hit.
const DECORATED: &str = "\
@Entry
@Component
struct Page {
  @State count: number = 0;

  build() {
    Text('hi')
  }
}

@interface
struct Tagged {
  value: number;
}

function tail(): void {}
";

/// A file that already carries a recovery error inside one of its items.
const DAMAGED: &str = "\
function broken(input: number): number {
  let doubled = input * 2
  return doubled + ;
}

function fine(): void {}
";

/// A lazy import clause and a following declaration: the item-local edits below
/// change the modifier and an alias, and must splice to exactly the whole-file
/// parse (including the parser-marked `lazy` token).
const LAZY_IMPORT: &str = "\
import lazy { Foo as Bar } from './dep';

function tail(): void {}
";

/// The ordinary clause the modifier-insertion row edits into a lazy clause.
const ORDINARY_IMPORT: &str = "\
import { Foo } from './dep';

function tail(): void {}
";

// ---------------------------------------------------------------- the corpus

const CASES: &[Case] = &[
    // -- hits: one edit inside each reparseable body -----------------------
    Case::hit(
        "function_body_rename",
        ITEMS,
        Edit::replace("doubled", 1, "tripled"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "function_body_inserts_a_statement",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 0, "let extra = 0;\n  "),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "function_body_deletes_a_statement",
        ITEMS,
        Edit::slice("  let doubled = input * 2;\n", 0, 0, 27, ""),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "function_renames_its_declaration",
        ITEMS,
        Edit::slice("compute(input", 0, 0, 7, "compute2"),
        SyntaxKind::FunctionDeclaration,
    ),
    // Import items are not item-reparseable by this rule (`ItemKindNotReparsable`),
    // with or without the lazy modifier. Both rows still go through the
    // equivalence assertion against an independent whole-file parse, which is
    // what pins the parser-marked lazy token and the following declaration.
    Case::fall(
        "lazy_import_alias_rename",
        LAZY_IMPORT,
        Edit::replace("Bar", 0, "Baz"),
        FallbackReason::ItemKindNotReparsable,
    ),
    Case::fall(
        "ordinary_import_gains_the_lazy_modifier",
        ORDINARY_IMPORT,
        Edit::insert_at("import ", 0, 7, "lazy "),
        FallbackReason::ItemKindNotReparsable,
    ),
    // A signature edit is still one edit inside one item: the parameter list
    // sits between the introducer and the closer, neither of which it touches,
    // so the parse stays item-local. The *lowering* boundary it moves is the
    // ItemTree summary (`tests/analysis/def_map.rs`), a separate stage.
    Case::hit(
        "function_changes_a_parameter_type",
        ITEMS,
        Edit::replace("input: number", 0, "input: string"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "class_method_body",
        ITEMS,
        Edit::replace("by", 1, "step"),
        SyntaxKind::ClassDeclaration,
    ),
    Case::hit(
        "class_renames_its_declaration",
        ITEMS,
        Edit::slice("class Holder", 0, 6, 6, "Holder2"),
        SyntaxKind::ClassDeclaration,
    ),
    Case::hit(
        "interface_member_type",
        ITEMS,
        Edit::replace("number", 4, "string"),
        SyntaxKind::InterfaceDeclaration,
    ),
    Case::hit(
        "namespace_member_body",
        ITEMS,
        Edit::replace("width", 1, "depth"),
        SyntaxKind::NamespaceDeclaration,
    ),
    Case::hit(
        "struct_member_name",
        ITEMS,
        Edit::slice("y: number;", 0, 0, 1, "z"),
        SyntaxKind::StructDeclaration,
    ),
    Case::hit(
        "enum_member_name",
        ITEMS,
        Edit::replace("Green", 0, "Amber"),
        SyntaxKind::EnumDeclaration,
    ),
    Case::hit(
        "decorated_struct_body",
        DECORATED,
        Edit::replace("count", 0, "total"),
        SyntaxKind::StructDeclaration,
    ),
    Case::hit(
        "decorated_struct_build_body",
        DECORATED,
        Edit::slice("build() {", 0, 0, 5, "render"),
        SyntaxKind::StructDeclaration,
    ),
    Case::hit(
        "annotation_declaration_body",
        DECORATED,
        Edit::replace("value", 0, "amount"),
        SyntaxKind::AnnotationDeclaration,
    ),
    // -- hits: multi-byte text either side of the edit ----------------------
    Case::hit(
        "wide_edits_after_a_two_byte_character",
        WIDE,
        Edit::replace("greeting", 1, "salutation"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "wide_edits_after_a_surrogate_pair",
        WIDE,
        Edit::replace("wave", 1, "flare"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "wide_inserts_a_multi_byte_identifier_character",
        WIDE,
        Edit::slice("café + greeting", 0, 5, 0, "é"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "wide_deletes_a_two_byte_character",
        WIDE,
        Edit::slice("café + greeting", 0, 3, 2, ""),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::hit(
        "wide_replaces_a_two_byte_character_with_a_longer_one",
        WIDE,
        Edit::slice("café + greeting", 0, 3, 2, "té"),
        SyntaxKind::FunctionDeclaration,
    ),
    Case::fall(
        "wide_edits_inside_a_multi_byte_string_literal",
        WIDE,
        Edit::slice("'héllo'", 0, 2, 2, "e"),
        FallbackReason::TouchedDelimiter,
    ),
    // -- fallbacks: the inserted text itself is lexically sensitive ---------
    Case::fall(
        "insert_open_brace",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "{"),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_close_brace",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "}"),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_double_quote",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "\""),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_single_quote",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "'"),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_backtick",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "`"),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_slash",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "/"),
        FallbackReason::InsertedDelimiter,
    ),
    Case::fall(
        "insert_backslash",
        ITEMS,
        Edit::insert_at("  return doubled;", 0, 2, "\\"),
        FallbackReason::InsertedDelimiter,
    ),
    // -- fallbacks: the replaced range touches a delimiter ------------------
    Case::fall(
        "insert_at_the_open_brace_of_the_body",
        ITEMS,
        Edit::insert_at("{\n  let doubled", 0, 1, ""),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_inside_a_string_literal",
        LEXICAL,
        Edit::slice("'a'", 0, 1, 1, "b"),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_removes_a_string_quote",
        LEXICAL,
        Edit::replace("'a'", 0, ""),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_inside_a_template_literal",
        LEXICAL,
        Edit::slice("`x${1 + 2}y`", 0, 1, 1, "z"),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_inside_a_regex_literal",
        LEXICAL,
        Edit::slice("/ab+c/g", 0, 2, 1, "z"),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_inside_a_line_comment",
        LEXICAL,
        Edit::slice("// a line comment here", 0, 4, 1, "small"),
        FallbackReason::TouchedDelimiter,
    ),
    Case::fall(
        "edit_inside_a_block_comment",
        LEXICAL,
        Edit::slice("/* a block", 0, 3, 1, "tiny"),
        FallbackReason::TouchedDelimiter,
    ),
    // A `/` that really is division is refused anyway: the byte it is made of
    // is the byte that opens a line comment, a block comment and a regular
    // expression, and which one it is depends on the token before it — the one
    // fact a partial reparse cannot reconstruct.
    Case::fall(
        "division_operator_is_refused_like_a_comment_opener",
        LEXICAL,
        Edit::slice("length / 2", 0, 6, 3, ""),
        FallbackReason::TouchedDelimiter,
    ),
    // -- fallbacks: the item's own boundary could move ----------------------
    Case::fall(
        "edit_the_item_introducer",
        ITEMS,
        Edit::slice("export function compute", 0, 0, 22, "export class compute"),
        FallbackReason::EditTouchesItemHead,
    ),
    Case::fall(
        "insert_before_the_item_introducer",
        ITEMS,
        Edit::insert_at("export function compute", 0, 0, ""),
        FallbackReason::EditTouchesItemHead,
    ),
    // The head region is not forbidden outright: what fixes the span is the
    // introducer and the closer, and an edit that leaves both alone keeps the
    // span. This one renames the declaration to a keyword-shaped name and stays
    // a hit, because the standalone reparse still yields exactly one clean
    // `FunctionDeclaration` over the same bytes.
    Case::hit(
        "rename_the_declaration_to_a_keyword_shaped_name",
        ITEMS,
        Edit::slice("function compute", 0, 9, 7, "class"),
        SyntaxKind::FunctionDeclaration,
    ),
    // Replacing the *declaration keyword* is different: the edit lands between
    // the introducer and the name, which the head check permits because it
    // touches neither, and the reparse is what refuses it — a `class` there is
    // not a function declaration any more.
    Case::fall(
        "replace_the_declaration_keyword",
        ITEMS,
        Edit::slice("export function", 0, 7, 8, "class"),
        FallbackReason::ReparseNotClean,
    ),
    Case::fall(
        "edit_the_item_closer",
        ITEMS,
        Edit::slice("  return doubled;\n}", 0, 18, 1, ""),
        FallbackReason::EditTouchesItemTail,
    ),
    Case::fall(
        "insert_after_the_item_closer",
        ITEMS,
        Edit::insert_at("  return doubled;\n}", 0, 19, ";"),
        FallbackReason::EditTouchesItemTail,
    ),
    Case::fall(
        "edit_in_inter_item_trivia",
        ITEMS,
        Edit::replace("\n\nclass Holder", 0, "const OTHER = 1;\n\nclass Holder"),
        FallbackReason::EditNotInsideOneItem,
    ),
    // A deletion that runs from inside one item's body, through its closer,
    // into the next item's head: it belongs to neither, which is the same
    // refusal as an edit in inter-item trivia.
    Case::fall(
        "edit_spanning_two_items",
        ITEMS,
        Edit::slice("return doubled;\n}\n\nclass Holder", 0, 6, 14, ""),
        FallbackReason::EditNotInsideOneItem,
    ),
    Case::fall(
        "edit_inside_a_non_reparseable_top_level_item",
        ITEMS,
        Edit::replace("10", 0, "20"),
        FallbackReason::ItemKindNotReparsable,
    ),
    // -- fallbacks: the item is not clean, before or after ------------------
    Case::damaged(
        "item_already_carries_a_recovery_error",
        DAMAGED,
        Edit::replace("doubled", 1, "tripled"),
        FallbackReason::ItemHasErrors,
    ),
    Case::fall(
        "edit_introduces_a_recovery_error",
        ITEMS,
        Edit::slice("return doubled;", 0, 7, 8, "doubled +"),
        FallbackReason::ReparseNotClean,
    ),
    // -- fallbacks: the edit names no range of the fixture at all ------------
    // The two ends of this group are the reasons the rule must answer *before*
    // it slices: an edit that leaves the text cannot be applied to it, so the
    // fallback has to be a whole-file parse of the text in hand rather than a
    // panic or a slice of bytes the text does not have.
    //
    // The range starts at the first byte after the last item's closer and runs
    // five bytes past the end of the file.
    Case::fall(
        "edit_runs_past_the_end_of_the_file",
        ITEMS,
        Edit::unapplicable("function last(): void {}", 0, 23, 0, "", 0, 5),
        FallbackReason::EditOutOfBounds,
    ),
    // `café` holds a two-byte `é`: offset 4 is its second byte, so this edit
    // starts inside a character.
    Case::fall(
        "edit_starts_inside_a_character",
        WIDE,
        Edit::unapplicable("café", 0, 4, 0, "x", 0, 0),
        FallbackReason::EditNotCharBoundary,
    ),
];

// ------------------------------------------------------------------ the rule

/// The reasons **only the splice** can produce: the plan accepted the edit as a
/// provable single-item edit, and reparsing the item on its own — or shifting
/// the outline, folds and errors around it — is what refused.
const SPLICE_ONLY: &[FallbackReason] = &[
    FallbackReason::ReparseShape,
    FallbackReason::ReparseNotClean,
    FallbackReason::FoldStraddlesItem,
    FallbackReason::ErrorStraddlesEdit,
];

/// Run one corpus row end to end: the decision it owes, the counters it moved,
/// and the equivalence the result has to have.
fn run_case(case: &Case) {
    let previous = parse_with_config(case.source, config());
    if case.clean {
        assert!(
            previous.errors.is_empty(),
            "fixture {:?} must parse cleanly: {:?}",
            case.name,
            previous.errors
        );
    } else {
        assert!(
            !previous.errors.is_empty(),
            "fixture {:?} must be damaged on purpose",
            case.name
        );
    }

    let (edit, new_text) = case.edit.resolve(case.source);
    let counters = IncrementalCounters::new();
    let outcome = reparse_after_edit(&counters, &previous, case.source, &edit, config());

    // The rule answers in two stages, and a row pins the stage it exercises.
    // [`ReparseDecision::decide`] is the **plan**: is this provably a
    // single-item edit? [`reparse_after_edit`] is the plan *plus* the splice,
    // which can still refuse a planned edit after reparsing the item on its
    // own. Pinning both stages together is what keeps the two honest.
    let planned = ReparseDecision::decide(&previous, case.source, &edit);
    match (planned, outcome.decision) {
        (ReparseDecision::Fallback(planned_reason), ReparseDecision::Fallback(reported)) => {
            assert_eq!(
                planned_reason, reported,
                "row {:?}: the plan refused for {:?} but the reparse reported {:?}",
                case.name, planned_reason, reported
            );
        }
        (ReparseDecision::Incremental { .. }, ReparseDecision::Fallback(reason)) => {
            assert!(
                SPLICE_ONLY.contains(&reason),
                "row {:?}: the plan accepted the edit, so only the splice may \
                 refuse it, and {reason:?} is not a splice reason",
                case.name
            );
        }
        (planned, decision) => assert_eq!(
            planned, decision,
            "row {:?}: the plan and the reparse disagree about being able to hit",
            case.name
        ),
    }
    match (case.expected, outcome.decision) {
        (
            Expected::Hit(kind),
            ReparseDecision::Incremental {
                item_kind,
                item_range,
            },
        ) => {
            assert_eq!(
                item_kind, kind,
                "row {:?} reparsed the wrong item kind",
                case.name
            );
            assert_eq!(
                item_range,
                reparsed_item_range(case.source, &edit),
                "row {:?} reports the item's range in the new source",
                case.name
            );
            assert_eq!(
                planned, outcome.decision,
                "row {:?}: a hit must be one the plan published",
                case.name
            );
        }
        (Expected::Fallback(reason), ReparseDecision::Fallback(reported)) => {
            assert_eq!(
                reported, reason,
                "row {:?} fell back for the wrong reason",
                case.name
            );
        }
        (wanted, decision) => panic!(
            "row {:?} expected {:?} but the rule decided {:?}",
            case.name, wanted, decision
        ),
    }

    // One edit, one decision: exactly one counter moved.
    let stats = counters.stats();
    assert_eq!(
        stats.hits + stats.fallbacks,
        1,
        "row {:?} must record exactly one decision",
        case.name
    );
    if outcome.decision.is_incremental() {
        assert_eq!(stats.hits, 1, "row {:?} is a hit", case.name);
        assert!(stats.reported_reasons().is_empty());
    } else {
        assert_eq!(stats.fallbacks, 1, "row {:?} is a fallback", case.name);
        assert_eq!(
            stats.reported_reasons(),
            vec![(
                outcome
                    .decision
                    .fallback_reason()
                    .expect("a fallback names a reason")
                    .name(),
                1
            )]
        );
    }

    assert_equals_full_parse(&outcome.output, &new_text, case.name);
}

/// The span the reparsed item must occupy in the new source: the span of the
/// smallest top-level outline item containing the edit, moved by the edit's
/// delta — which is what the item's byte-identical introducer and closer make
/// true.
fn reparsed_item_range(source: &str, edit: &ByteEdit) -> TextRange {
    let previous = parse_with_config(source, config());
    let item = previous
        .module
        .items
        .iter()
        .filter(|item| {
            item.range.start() <= edit.range.start() && edit.range.end() <= item.range.end()
        })
        .min_by_key(|item| u32::from(item.range.len()))
        .expect("the fixture holds the edited item");
    let end = isize::try_from(u32::from(item.range.end())).expect("a range end fits in isize")
        + edit.delta();
    TextRange::new(
        item.range.start(),
        TextPosition::from(u32::try_from(end).expect("a moved range end is a text size")),
    )
}

#[test]
fn the_decision_and_the_equivalence_hold_for_every_corpus_row() {
    assert!(
        CASES.len() >= 30,
        "the corpus is the coverage: {} rows is not a corpus",
        CASES.len()
    );
    for case in CASES {
        run_case(case);
    }
}

/// The reasons **no row of [`CASES`] produces**, each with the reason it has no
/// row.
///
/// This is the other half of the coverage claim: the test below walks
/// [`FallbackReason::ALL`] and requires every reason to be either produced by a
/// row or named here, so a reason cannot be added without someone deciding which
/// list it belongs in, and the module doc's count is checked rather than
/// asserted.
const ROW_LESS_REASONS: &[(FallbackReason, &str)] = &[
    (
        FallbackReason::ReparseShape,
        "the splice's shape check: the corpus's shape-changing rows are refused by the item's own \
         error check first (`replace_the_declaration_keyword` falls back with ReparseNotClean), so \
         no row reaches a standalone parse that is clean but of the wrong shape",
    ),
    (
        FallbackReason::OutlineShape,
        "the splice's outline-composition check: no fixture makes the previous outline disagree \
         with the item span the plan proved",
    ),
    (
        FallbackReason::FoldStraddlesItem,
        "the splice's fold-composition check: no fixture has a brace group starting before the \
         item and ending inside it",
    ),
    (
        FallbackReason::ErrorStraddlesEdit,
        "the splice's error-shift check, reached through `shifted_errors`: the plan's ItemHasErrors \
         condition already refuses every row whose item or file error crosses the edit, so the \
         check is a second line for a case the corpus cannot construct",
    ),
    (
        FallbackReason::NoPredecessor,
        "a caller-side reason rather than a rule reason: a row always has its previous parse in \
         hand, so it is exercised by `an_edit_with_no_previous_parse_records_no_predecessor`, \
         which drives the real pipeline",
    ),
    (
        FallbackReason::PredecessorTextMismatch,
        "a caller-side reason rather than a rule reason: exercised by \
         `a_cached_parse_of_other_text_records_predecessor_text_mismatch` and by \
         `a_deleted_insertion_whose_range_leaves_the_cached_predecessor_falls_back`, which drive \
         the real pipeline",
    ),
];

#[test]
fn every_named_fallback_trigger_is_either_exercised_or_explained() {
    let mut covered: Vec<&'static str> = CASES
        .iter()
        .filter_map(|case| match case.expected {
            Expected::Fallback(reason) => Some(reason.name()),
            Expected::Hit(_) => None,
        })
        .collect();
    covered.sort_unstable();
    covered.dedup();
    let row_less: Vec<&'static str> = ROW_LESS_REASONS
        .iter()
        .map(|(reason, _)| reason.name())
        .collect();
    let mut exercised = 0;
    for reason in FallbackReason::ALL {
        let name = reason.name();
        let in_rows = covered.contains(&name);
        let explained = row_less.contains(&name);
        assert!(
            in_rows ^ explained,
            "the {name:?} trigger is {} a corpus row and {} named as row-less; every reason must be \
             exactly one of the two",
            if in_rows { "" } else { "not in" },
            if explained { "also" } else { "not" },
        );
        if in_rows {
            exercised += 1;
        } else {
            let (_, why) = ROW_LESS_REASONS
                .iter()
                .find(|(listed, _)| listed.name() == name)
                .expect("the row-less list was just matched by name");
            assert!(!why.is_empty(), "the {name:?} gap needs a reason");
        }
    }
    assert_eq!(
        exercised, 10,
        "the module doc says ten of the sixteen reasons are exercised by a row"
    );
}

// ----------------------------------------------------------------- the splice

/// Every root child of `node` that is itself a node, as the tree holds it —
/// which is what makes an identity comparison meaningful.
fn root_arcs(node: &GreenNode) -> Vec<GreenNode> {
    node.children()
        .into_iter()
        .filter_map(|child| match child {
            GreenElement::Node(node) => Some(node),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// A long chain of hits must not make the tree's retained storage grow.
///
/// Every hit rebuilds exactly one item, so the *live* tree is "the file's
/// arenas plus the current item" no matter how many rounds have run. A splice
/// that appends its arena instead of rebuilding its predecessor's keeps the
/// previous version's root and item arena alive for good, which is invisible to
/// a whole-file benchmark and to a one-edit test: it only shows up as growth per
/// round. This is that measurement.
#[test]
fn a_long_edit_chain_keeps_the_retained_tree_bounded() {
    // Same-length replacements of one digit, so each round rebuilds an item of
    // the same shape and the only variable is the number of rounds.
    const ROUNDS: [(&str, &str); 9] = [
        ("input * 2", "3"),
        ("input * 3", "4"),
        ("input * 4", "5"),
        ("input * 5", "6"),
        ("input * 6", "7"),
        ("input * 7", "8"),
        ("input * 8", "9"),
        ("input * 9", "1"),
        ("input * 1", "2"),
    ];
    const HITS: usize = 24;

    let mut text = ITEMS.to_string();
    let mut output = parse_with_config(&text, config());
    let single_parse = output.green.retained_bytes();
    let mut sizes = Vec::with_capacity(HITS);
    for round in 0..HITS {
        let (anchor, insert) = ROUNDS[round % ROUNDS.len()];
        let edit = Edit::slice(anchor, 0, "input * ".len(), 1, insert);
        let (edit, new_source) = edit.resolve(&text);
        let outcome =
            reparse_after_edit(&IncrementalCounters::new(), &output, &text, &edit, config());
        assert!(
            outcome.decision.is_incremental(),
            "round {round} must hit, decided {:?}",
            outcome.decision
        );
        text = new_source;
        output = outcome.output;
        assert_eq!(
            output.green.text(),
            text,
            "round {round} must stay lossless"
        );
        sizes.push(output.green.retained_bytes());
    }

    let after_one = sizes[0];
    let after_all = *sizes.last().expect("the chain has hits");
    assert!(
        after_all <= after_one + 512,
        "the retained tree grew with the number of hits: {after_one} B after one hit, \
         {after_all} B after {HITS} (a splice that appends its arena keeps one dead \
         arena per round alive)"
    );
    assert!(
        after_all <= 2 * single_parse,
        "the edit chain's tree ({after_all} B) must stay the same order as one \
         whole-file parse ({single_parse} B)"
    );
}

/// Editing **different** top-level items in rotation must not grow the tree
/// either.
///
/// The single-item chain above is the case where every splice rebuilds the
/// arena its predecessor was built in. Rotating across items is the case where
/// that is not provable — the previous item lives in an arena the new root does
/// not name as its own — so the splice has to append. Without releasing the
/// slots the new root cannot reach, each append leaves the superseded item's
/// arena (and, once every item has moved, the whole-file arena) in the list
/// while nothing references it: the retained set grows by an arena per round.
/// This is the acceptance clause's own scenario ("100 rounds of edit/jump/
/// close"), so it is measured directly.
#[test]
fn rotating_edits_across_items_keep_the_tree_bounded() {
    // One same-length identifier edit per top-level item, toggling between two
    // spellings so each round's anchor is the text the previous round left.
    const ROTATION: [(&str, &str); 4] = [
        ("doubled", "doubles"), // function body
        ("bump", "bumq"),       // class member
        ("width", "widtg"),     // interface member (the first `width`)
        ("area", "areb"),       // namespace member
    ];
    const ROUNDS: usize = 100;

    let mut text = ITEMS.to_string();
    let mut output = parse_with_config(&text, config());
    let single_parse = output.green.retained_bytes();
    let mut toggles = [false; ROTATION.len()];
    let mut samples: Vec<(usize, usize, usize)> = Vec::new();
    for round in 0..ROUNDS {
        let item = round % ROTATION.len();
        let (first, second) = ROTATION[item];
        let (current, next) = if toggles[item] {
            (second, first)
        } else {
            (first, second)
        };
        let edit = Edit::slice(current, 0, current.len() - 1, 1, &next[next.len() - 1..]);
        let (edit, new_source) = edit.resolve(&text);
        let outcome =
            reparse_after_edit(&IncrementalCounters::new(), &output, &text, &edit, config());
        assert!(
            outcome.decision.is_incremental(),
            "round {round} (item {item}) must hit, decided {:?}",
            outcome.decision
        );
        text = new_source;
        output = outcome.output;
        toggles[item] = !toggles[item];
        assert_eq!(
            output.green.text(),
            text,
            "round {round} must stay lossless"
        );
        if matches!(round + 1, 1 | 2 | 5 | 10 | ROUNDS) {
            samples.push((
                round + 1,
                output.green.retained_bytes(),
                output.green.arena_count(),
            ));
        }
    }

    let first = samples.first().copied().expect("the chain has hits");
    let last = samples.last().copied().expect("the chain has hits");
    let at5 = samples
        .iter()
        .find(|(round, _, _)| *round == 5)
        .copied()
        .expect("round 5 is sampled");
    assert!(
        last.1 <= at5.1 + 512,
        "retained storage grew after the rotation reached steady state: {samples:?}"
    );
    assert!(
        last.2 <= ROTATION.len() + 2,
        "the arena list grew with the number of rounds: {samples:?}"
    );
    assert_eq!(
        last.2, at5.2,
        "the arena list must be stable once every item has been edited: {samples:?}"
    );
    // Steady state is the whole-file arena plus one arena per edited item, so a
    // few times a single parse is the right order — what must not happen is a
    // per-round term, which the plateau assertions above already rule out.
    assert!(
        last.1 <= 3 * single_parse,
        "the rotated tree ({} B) must stay the same order as one whole-file parse \
         ({single_parse} B): {samples:?}",
        last.1
    );
    assert!(first.2 <= ROTATION.len() + 2, "{samples:?}");
}

/// A tree assembled through the **public** constructor whose arena graph
/// breaks the invariant the release relies on.
///
/// `two = with_children([f, g])` puts `f` in the parse's arena (0) and a copy
/// of `g` together with the new root in arena 1. Feeding `two`'s own root back
/// in (`three = with_children([g₁, two])`) puts the new root in arena 2, whose
/// edges name only arena 1 — while arena 1's root record still names arena 0.
/// So arena 0 is reachable *through* a shared node but not through any root
/// edge: exactly the shape a reachable-set release would empty out from under
/// that node.
fn public_constructor_chain() -> (String, GreenNode) {
    let f = parse_with_config("function f() { return 1; }", config());
    let g = parse_with_config("function g() { return 2; }", config());
    let GreenElement::Node(item_f) = f.green.children().at(0) else {
        panic!("the fixture holds a function");
    };
    let GreenElement::Node(item_g) = g.green.children().at(0) else {
        panic!("the fixture holds a function");
    };
    let two = GreenNode::with_children(SyntaxKind::SourceFile, vec![item_f, item_g]);
    let GreenElement::Node(inner_g) = two.children().at(1) else {
        panic!("the rebuilt root holds the copied function");
    };
    let three = GreenNode::with_children(SyntaxKind::SourceFile, vec![inner_g, two]);
    let text = three.text();
    (text, three)
}

/// Splice a tree the **public** constructor assembled: `ParseOutput.green` is
/// `pub`, so this is a path an external crate can take. The tree breaks the
/// release invariant, so the splice must not release — and the answer must
/// still be traversable, which is what a release would break.
#[test]
fn a_splice_over_a_public_constructor_chain_does_not_release() {
    let (text, tree) = public_constructor_chain();
    assert_eq!(tree.arena_count(), 3, "three slots before the splice");
    let mut previous = parse_with_config(&text, config());
    previous.green = tree;

    let edit = Edit::slice("return 2", 0, 7, 1, "3");
    let (edit, new_text) = edit.resolve(&text);
    let output = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        &text,
        &edit,
        config(),
    );

    assert!(
        output.decision.is_incremental(),
        "the first item is a reparseable declaration, decided {:?}",
        output.decision
    );
    assert_eq!(
        output.output.green.text(),
        new_text,
        "the shared root's edges must not point at a released slot"
    );
    assert!(
        !output.output.green.tokens().is_empty(),
        "every token of the shared subtree must still be there"
    );
    assert_eq!(
        output.output.green.arena_count(),
        4,
        "an appended slot, not a release: the splice keeps the arena the shared \
         root reads"
    );
}

/// The same chain, spliced twice: the second hit takes the `replacing`
/// fast path, whose arena mark is inherited. If that inheritance were dropped,
/// the second splice would release the arena the shared root's edges name and
/// the answer would panic on `text()`.
#[test]
fn a_splice_chain_over_a_public_constructor_chain_never_releases() {
    let (text, tree) = public_constructor_chain();
    let mut previous = parse_with_config(&text, config());
    previous.green = tree;

    let first = Edit::slice("return 2", 0, 7, 1, "3");
    let (first, text_one) = first.resolve(&text);
    let one = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        &text,
        &first,
        config(),
    );
    assert!(one.decision.is_incremental(), "{:?}", one.decision);
    assert_eq!(one.output.green.arena_count(), 4);

    let second = Edit::slice("return 3", 0, 7, 1, "4");
    let (second, text_two) = second.resolve(&text_one);
    let two = reparse_after_edit(
        &IncrementalCounters::new(),
        &one.output,
        &text_one,
        &second,
        config(),
    );
    assert!(two.decision.is_incremental(), "{:?}", two.decision);
    assert_eq!(
        two.output.green.text(),
        text_two,
        "the second splice rebuilds its predecessor's arena; it must not release \
         what the shared root reads"
    );
    assert!(!two.output.green.tokens().is_empty());
    assert_eq!(
        two.output.green.arena_count(),
        4,
        "the replacing path inherits the mark, so the slot count does not move"
    );
}

#[test]
fn a_hit_reuses_every_sibling_subtree_by_identity() {
    let source = ITEMS;
    let (edit, new_source) = Edit::replace("doubled", 1, "tripled").resolve(source);
    let previous = parse_with_config(source, config());
    let outcome = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        source,
        &edit,
        config(),
    );
    assert!(
        outcome.decision.is_incremental(),
        "a body edit inside a clean function must hit, decided {:?}",
        outcome.decision
    );

    let before = root_arcs(&previous.green);
    let after = root_arcs(&outcome.output.green);
    assert_eq!(
        before.len(),
        after.len(),
        "a splice replaces one item, it never adds or drops one"
    );
    let shared = before
        .iter()
        .zip(&after)
        .filter(|(old, new)| old.is_same_node(new))
        .count();
    assert_eq!(
        shared,
        before.len() - 1,
        "every other top-level sibling must be the *same* node after the splice"
    );
    let old_edited = before
        .iter()
        .find(|node| node.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the fixture holds a function");
    let new_edited = after
        .iter()
        .find(|node| node.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the splice holds a function");
    assert!(
        !old_edited.is_same_node(new_edited),
        "the edited item is the one subtree that must be rebuilt"
    );

    // Reuse is sound here only because a green node is one arena slot — a kind,
    // a text length and a range of 8-byte child references — over token records
    // whose ranges are bound to their own immutable text generation: there is no
    // parent pointer, no stored file position and no interning table, so a
    // reused subtree reads exactly the text it was cut from, and the decision
    // proves that text is byte-identical in the new source.
    // The spliced tree therefore stays lossless.
    assert_equals_full_parse(&outcome.output, &new_source, "a hit reuses its siblings");
}

/// The dynamic-import merge of rides the same splice: a hit over
/// an item that *holds* an `import(…)` must reproduce the whole file's record
/// list exactly — the replaced item's records from the standalone reparse, a
/// record before the item untouched, a record after the edit shifted. The
/// equality against an independent whole-file parse is the claim; the
/// fixture is built so all three branches occur at once.
#[test]
fn a_hit_merges_dynamic_import_records_exactly_like_the_full_parse() {
    let source = "\
function head(): number {
  const early = import('./early');
  return 1;
}
function middle(): number {
  let doubled = 2;
  const inner = import('./inner');
  return doubled;
}
function tail(): number {
  const late = import('./late');
  return 3;
}
";
    // One byte longer than the identifier it replaces, so the record after
    // the edit must be *shifted*, not merely re-kept.
    let (edit, new_source) = Edit::replace("doubled", 0, "tripled2").resolve(source);
    let previous = parse_with_config(source, config());
    assert_eq!(
        previous.module.dynamic_imports.len(),
        3,
        "the fixture must actually record one dynamic import per function"
    );
    let outcome = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        source,
        &edit,
        config(),
    );
    assert!(
        outcome.decision.is_incremental(),
        "a body edit inside a clean function must hit, decided {:?}",
        outcome.decision
    );
    assert_eq!(
        outcome.output.module.dynamic_imports.len(),
        3,
        "the merge neither drops nor duplicates a record"
    );
    assert_equals_full_parse(
        &outcome.output,
        &new_source,
        "dynamic-import records across the splice",
    );
}

// -------------------------------------------------------------- the pipeline

fn pipeline_uri() -> String {
    path_to_uri(Path::new(PIPELINE_PATH))
}

/// A host holding `source` as its one open document, parsed once so the cache
/// holds a predecessor for the edits that follow.
fn pipeline_host(source: &str) -> (AnalysisHost, String) {
    let uri = pipeline_uri();
    let mut host = AnalysisHost::new(empty_project(DEFAULT_DIGEST), Arc::new(SdkModel::empty()));
    host.open(Document::new(uri.clone(), 1, source));
    host.snapshot()
        .parse_file(Path::new(PIPELINE_PATH))
        .expect("the open document parses");
    (host, uri)
}

/// The same host without the baseline parse, so the first change has no
/// predecessor to splice into.
fn unparsed_pipeline_host(source: &str) -> (AnalysisHost, String) {
    let uri = pipeline_uri();
    let mut host = AnalysisHost::new(empty_project(DEFAULT_DIGEST), Arc::new(SdkModel::empty()));
    host.open(Document::new(uri.clone(), 1, source));
    (host, uri)
}

/// Apply one LSP ranged change at `edit`'s byte range, letting the document
/// resolve the UTF-16 positions the protocol requires, and return the text the
/// batch produced.
fn apply_change(
    host: &mut AnalysisHost,
    uri: &str,
    version: i32,
    text: &str,
    edit: &Edit,
) -> String {
    let (byte_edit, new_text) = edit.resolve(text);
    let range = lsp_range(
        text,
        usize::from(byte_edit.range.start())..usize::from(byte_edit.range.end()),
    )
    .expect("a fixture byte range resolves to an LSP range");
    host.change(
        uri,
        version,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(range),
            range_length: None,
            text: byte_edit.inserted.clone(),
        }],
    )
    .expect("the batch applies");
    new_text
}

/// Parse the open document out of a fresh snapshot.
fn pipeline_parse(host: &AnalysisHost) -> Arc<ParsedFile> {
    host.snapshot()
        .parse_file(Path::new(PIPELINE_PATH))
        .expect("the open document parses")
}

#[test]
fn a_body_edit_through_the_pipeline_hits_and_matches_a_full_parse() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let new_text = apply_change(
        &mut host,
        &uri,
        2,
        PIPELINE_SOURCE,
        &Edit::replace("doubled", 1, "tripled"),
    );

    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, &new_text, "pipeline body edit");
    let stats = host.incremental_reparse_stats();
    assert_eq!(stats.hits, 1, "one body edit is one hit");
    assert_eq!(
        stats.fallbacks, 0,
        "a body edit over a clean file never falls back"
    );
    assert!(stats.reported_reasons().is_empty());
    // The snapshot reports the session's numbers, not a private tally.
    assert_eq!(host.snapshot().incremental_reparse_stats(), stats);
}

#[test]
fn a_fallback_through_the_pipeline_is_recorded_with_its_reason() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let new_text = apply_change(
        &mut host,
        &uri,
        2,
        PIPELINE_SOURCE,
        &Edit::slice("return doubled;", 0, 7, 8, "doubled +"),
    );

    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, &new_text, "pipeline damaged edit");
    let stats = host.incremental_reparse_stats();
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.fallbacks, 1);
    assert_eq!(
        stats.reported_reasons(),
        vec![(FallbackReason::ReparseNotClean.name(), 1)]
    );
}

#[test]
fn an_edit_with_no_previous_parse_records_no_predecessor() {
    let (mut host, uri) = unparsed_pipeline_host(PIPELINE_SOURCE);
    let new_text = apply_change(
        &mut host,
        &uri,
        2,
        PIPELINE_SOURCE,
        &Edit::replace("doubled", 1, "tripled"),
    );

    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, &new_text, "first edit of a session");
    let stats = host.incremental_reparse_stats();
    assert_eq!(stats.hits, 0, "there was nothing to splice into");
    assert_eq!(
        stats.reported_reasons(),
        vec![(FallbackReason::NoPredecessor.name(), 1)]
    );
}

#[test]
fn a_cached_parse_of_other_text_records_predecessor_text_mismatch() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    // Reopening with a text that is *not* one ranged change away from what the
    // cache holds leaves a cached parse this edit does not describe.
    let reopened = PIPELINE_SOURCE.replace("doubled", "quadruple");
    assert!(host.close(&uri));
    host.open(Document::new(uri.clone(), 5, &reopened));

    let new_text = apply_change(
        &mut host,
        &uri,
        6,
        &reopened,
        &Edit::replace("quadruple", 1, "quintuple"),
    );
    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, &new_text, "reopened document");
    let stats = host.incremental_reparse_stats();
    assert_eq!(stats.hits, 0, "a stale predecessor is never spliced into");
    assert_eq!(
        stats.reported_reasons(),
        vec![(FallbackReason::PredecessorTextMismatch.name(), 1)]
    );
}

/// The edit whose deletion range runs past the end of the text the cache holds
/// must be refused, not subtracted past zero.
///
/// Two ranged changes with no parse between them leave the host holding the
/// *second* (a deletion) while the cache still holds a parse of the original
/// text. That deletion removes more bytes than the cached text has, so the
/// predecessor check has to answer `false` before it computes
/// `len + inserted - removed` — the arithmetic used to underflow here and panic
/// in every build with overflow checks on.
#[test]
fn a_deleted_insertion_whose_range_leaves_the_cached_predecessor_falls_back() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let pad = "\n".repeat(4096);
    let end = PIPELINE_SOURCE.len();
    assert!(
        end < pad.len(),
        "the repro needs the cached text to be shorter than the insertion"
    );

    let insert_range =
        lsp_range(PIPELINE_SOURCE, end..end).expect("the end of the file is a range");
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(insert_range),
            range_length: None,
            text: pad.clone(),
        }],
    )
    .expect("the insertion applies");
    let grown = format!("{PIPELINE_SOURCE}{pad}");

    let delete_range =
        lsp_range(&grown, end..end + pad.len()).expect("the inserted block is a range");
    host.change(
        &uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(delete_range),
            range_length: None,
            text: String::new(),
        }],
    )
    .expect("the deletion applies");

    // The document is back where it started, but the recorded edit is the
    // deletion, and the cached parse is of the text it no longer describes.
    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, PIPELINE_SOURCE, "deleted insertion");
    let stats = host.incremental_reparse_stats();
    assert_eq!(
        stats.hits, 0,
        "an edit past the cached text's end is no predecessor"
    );
    assert_eq!(stats.fallbacks, 1, "the reparse must fall back, not panic");
    assert_eq!(
        stats.reported_reasons(),
        vec![(FallbackReason::PredecessorTextMismatch.name(), 1)]
    );
}

#[test]
fn a_multi_change_batch_is_not_an_edit_driven_reparse() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    // Two ranged changes in one batch are two ranges over two *different*
    // texts, so neither describes the difference a single reparse would need.
    let first_start = locate(PIPELINE_SOURCE, "doubled", 1);
    let first = lsp_range(PIPELINE_SOURCE, first_start..first_start + 7).expect("range");
    let middle = format!(
        "{}{}{}",
        &PIPELINE_SOURCE[..first_start],
        "tripled",
        &PIPELINE_SOURCE[first_start + 7..]
    );
    let second_start = locate(&middle, "value", 0);
    let second = lsp_range(&middle, second_start..second_start + 5).expect("range");
    host.change(
        &uri,
        2,
        &[
            lsp_types::TextDocumentContentChangeEvent {
                range: Some(first),
                range_length: None,
                text: "tripled".to_string(),
            },
            lsp_types::TextDocumentContentChangeEvent {
                range: Some(second),
                range_length: None,
                text: "amount".to_string(),
            },
        ],
    )
    .expect("the batch applies");

    let expected = middle.replacen("value", "amount", 1);
    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, &expected, "multi-change batch");

    let stats = host.incremental_reparse_stats();
    assert_eq!(
        stats.hits, 0,
        "a multi-change batch has no single provable edit"
    );
    assert_eq!(
        stats.fallbacks, 0,
        "and so it is not a refusal either: nothing asked for an incremental reparse"
    );
}

#[test]
fn a_full_text_replacement_is_not_an_edit_driven_reparse() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let replacement = "function only(): void {}\n";
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: replacement.to_string(),
        }],
    )
    .expect("the batch applies");

    let parsed = pipeline_parse(&host);
    assert_equals_full_parse(&parsed.output, replacement, "full replacement");
    let stats = host.incremental_reparse_stats();
    assert_eq!(
        stats.hits, 0,
        "a full replacement is not one edit over the old text"
    );
    assert_eq!(stats.fallbacks, 0);
}

#[test]
fn closing_a_document_drops_its_predecessor() {
    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let new_text = apply_change(
        &mut host,
        &uri,
        2,
        PIPELINE_SOURCE,
        &Edit::replace("doubled", 1, "tripled"),
    );
    assert!(
        pipeline_parse(&host)
            .output
            .green
            .text()
            .contains("tripled")
    );
    let before = host.incremental_reparse_stats();
    assert_eq!(before.hits, 1, "the edit before the close hit");

    // Closing falls back to the published disk text, whose predecessor is not
    // the overlay this host was editing, so the recorded edit goes with the
    // document. Reopening with the *same* text proves it: the cache still holds
    // a usable entry, yet this parse is not an edit-driven reparse at all.
    assert!(host.close(&uri));
    host.open(Document::new(uri.clone(), 9, PIPELINE_SOURCE));
    assert_equals_full_parse(
        &pipeline_parse(&host).output,
        PIPELINE_SOURCE,
        "first parse after a reopen",
    );
    let after_reopen = host.incremental_reparse_stats();
    assert_eq!(
        after_reopen.hits, before.hits,
        "the reopen did not resurrect the closed document's edit"
    );
    assert_eq!(after_reopen.fallbacks, before.fallbacks);

    // The reopened session is healthy: its next edit reparses against the parse
    // it just admitted, which is a real predecessor this time.
    let edited = apply_change(
        &mut host,
        &uri,
        10,
        PIPELINE_SOURCE,
        &Edit::replace("doubled", 1, "quadruple"),
    );
    assert_equals_full_parse(
        &pipeline_parse(&host).output,
        &edited,
        "edit after a reopen",
    );
    let after = host.incremental_reparse_stats();
    assert_eq!(after.hits, before.hits + 1);
    assert_eq!(after.fallbacks, before.fallbacks);
    assert!(after.reported_reasons().is_empty());
    let _ = new_text;
}

#[test]
fn repeated_edits_stay_correct_and_leave_no_state_behind() {
    // A chain that alternates safe body edits with two that break
    // tokenization. Every parse is compared against an independent full parse
    // of the same text, and the counters must account for every one of them.
    let chain: &[(Edit, bool)] = &[
        (Edit::replace("doubled", 1, "tripled"), true),
        (Edit::slice("tripled;", 0, 0, 7, "tripled +"), false),
        // The file is still broken here, so the repair cannot be spliced in
        // either: the *previous* parse carries the recovery error.
        (Edit::slice("tripled +;", 0, 0, 9, "quad"), false),
        (
            Edit::insert_at("  return quad;", 0, 0, "let extra = 1;\n  "),
            true,
        ),
        (Edit::slice("let extra = 1;\n", 0, 0, 15, ""), true),
        (Edit::replace("by", 1, "amount"), true),
    ];

    let (mut host, uri) = pipeline_host(PIPELINE_SOURCE);
    let mut text = PIPELINE_SOURCE.to_string();
    for (index, (edit, _)) in chain.iter().enumerate() {
        let version = i32::try_from(index + 2).expect("a small version");
        text = apply_change(&mut host, &uri, version, &text, edit);
        let parsed = pipeline_parse(&host);
        assert_equals_full_parse(&parsed.output, &text, &format!("chain step {index}"));
        let stats = host.incremental_reparse_stats();
        assert_eq!(
            stats.hits + stats.fallbacks,
            index + 1,
            "step {index} must record exactly one decision"
        );
    }

    let stats = host.incremental_reparse_stats();
    assert_eq!(
        stats.fallbacks,
        2,
        "only the two edits that broke tokenization were refused: {:?}",
        stats.reported_reasons()
    );
    assert_eq!(stats.hits, chain.len() - 2);
    assert_eq!(
        stats.reported_reasons(),
        vec![
            (FallbackReason::ItemHasErrors.name(), 1),
            (FallbackReason::ReparseNotClean.name(), 1),
        ],
        "the chain recovers: the repair falls back once, then hits again"
    );
}

#[test]
fn a_utf16_change_beside_a_surrogate_pair_hits_and_matches_a_full_parse() {
    // The edit and the surrogate pair sit on **one line**: a byte offset and a
    // UTF-16 offset disagree about where the edit starts there, so this is the
    // row an off-by-N cannot hide in.
    let source = "\
function wide(): number {
  const wave = '\u{1F680}'; let total = 1;
  return total;
}

function tail(): void {}
";
    let (mut host, uri) = pipeline_host(source);
    let start = locate(source, "total = 1;", 0);
    let end = start + "total = 1;".len();
    let range = lsp_range(source, start..end).expect("a UTF-16 range");
    // The projection is what makes the row meaningful: the rocket *above* the
    // edit is one UTF-16 unit and four bytes, so the two addressings of this
    // same line already disagree before the edit starts.
    let line = source
        .lines()
        .nth(1)
        .expect("the fixture has a second line");
    assert_eq!(
        line.len() - line.chars().count(),
        3,
        "the surrogate pair above the edit makes the line's bytes and its UTF-16 \
         units disagree, which is the off-by-N this row is here to catch"
    );
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(range),
            range_length: None,
            text: "total = 42;".to_string(),
        }],
    )
    .expect("the batch applies");

    let new_text = source.replace("total = 1;", "total = 42;");
    assert_equals_full_parse(&pipeline_parse(&host).output, &new_text, "utf-16 change");
    assert_eq!(
        host.incremental_reparse_stats().hits,
        1,
        "an ASCII edit beside a surrogate pair is still one safe hit"
    );
}

// ------------------------------------------------------------------ baseline

/// How many nodes of `node` start inside `range`.
fn nodes_within(node: &GreenNode, start: TextPosition, range: TextRange, out: &mut usize) {
    let mut offset = start;
    if start >= range.start() && start < range.end() {
        *out += 1;
    }
    for child in node.children() {
        match child {
            GreenElement::Node(child) => {
                nodes_within(&child, offset, range, out);
                offset += child.text_len();
            }
            GreenElement::Token(token) => offset += token.text_len(),
        }
    }
}

fn count_nodes(node: &GreenNode) -> usize {
    let whole = TextRange::new(
        TextPosition::from(0),
        TextPosition::from(u32::from(node.text_len())),
    );
    let mut out = 0;
    nodes_within(node, TextPosition::from(0), whole, &mut out);
    out
}

/// A file of `items` independent function items, for the batch baseline: the
/// point of the measurement is the share of a *large* file one hit rebuilds,
/// which a three-item fixture would round away.
fn baseline_source(items: usize) -> String {
    let mut source = String::new();
    for index in 0..items {
        source.push_str(&format!(
            "function step{index}(input: number): number {{\n  \
             let doubled = input * {index};\n  \
             return doubled;\n}}\n\n"
        ));
    }
    source
}

#[test]
fn the_batch_baseline_is_a_work_measurement_not_a_timing_gate() {
    // The deterministic quantity: how much of the tree one batch of body edits
    // actually rebuilt. A hit rebuilds exactly one top-level item, so the
    // rebuilt share is the edited item's node count over the whole file's — a
    // property of the rule, not of the machine.
    const ITEMS: usize = 48;
    const BATCH: usize = 64;
    let source = baseline_source(ITEMS);
    let (mut host, uri) = pipeline_host(&source);
    let whole_file = parse_with_config(&source, config());
    let whole_nodes = count_nodes(&whole_file.green);

    // Both renames replace seven bytes with seven, so the item's span — and
    // therefore the range this measurement counts inside — is the same in
    // every step.
    let (sample_edit, _) = Edit::replace("doubled", 1, "tripled").resolve(&source);
    let sample = ReparseDecision::decide(&whole_file, &source, &sample_edit);
    let ReparseDecision::Incremental { item_range, .. } = sample else {
        panic!("the baseline edit must hit, decided {sample:?}");
    };

    let mut text = source.clone();
    let started = Instant::now();
    for index in 0..BATCH {
        let version = i32::try_from(index + 2).expect("a small version");
        // Alternate between the two names so each step is a real seven-for-seven
        // replacement and the item's span never moves.
        let edit = if index % 2 == 0 {
            Edit::replace("doubled", 1, "tripled")
        } else {
            Edit::replace("tripled", 0, "doubled")
        };
        text = apply_change(&mut host, &uri, version, &text, &edit);
        let parsed = pipeline_parse(&host);
        assert_equals_full_parse(&parsed.output, &text, &format!("baseline step {index}"));
    }
    let elapsed = started.elapsed();

    let stats = host.incremental_reparse_stats();
    assert_eq!(stats.hits, BATCH, "every edit in the baseline batch hits");
    assert_eq!(stats.fallbacks, 0);
    assert!(stats.reported_reasons().is_empty());

    let mut rebuilt = 0usize;
    nodes_within(
        &whole_file.green,
        TextPosition::from(0),
        item_range,
        &mut rebuilt,
    );
    // The pinned claim: a hit's work is bounded by its item, so on a file of
    // {ITEMS} sibling items it rebuilds a small, item-sized slice rather than
    // the whole file.
    assert!(
        rebuilt * 10 < whole_nodes,
        "one hit rebuilt {rebuilt} of {whole_nodes} nodes; that is not item-sized"
    );

    // Reported, never asserted: the convention `tests/performance/memory_baseline.rs`
    // established. A wall-clock number is machine-dependent, so no test here
    // may compare one against a threshold.
    let rebuilt = f64::from(u32::try_from(rebuilt).expect("a small count"));
    let whole = f64::from(u32::try_from(whole_nodes).expect("a small count"));
    println!(
        "incremental baseline: {ITEMS} items, {whole_nodes} nodes per file, {BATCH} body \
         edits; hits={} fallbacks={}; {rebuilt} nodes rebuilt per hit \
         ({:.2}% of the file, {BATCH} full parses would have rebuilt {:.2}%); {elapsed:?} elapsed",
        stats.hits,
        stats.fallbacks,
        100.0 * rebuilt / whole,
        100.0,
    );
}
