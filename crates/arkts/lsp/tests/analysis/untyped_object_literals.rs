//! `arkts-no-untyped-obj-literals` through both production
//! entries.
//!
//! The rule lives in the shared analysis pipeline, so the LSP publication edge
//! (`internal_diagnostics`) and `analysis::check::diagnostics` must answer the
//! same code, message and range for one source. The test also pins the stage
//! gate: the restriction belongs to `Full`; `Semantic` stops before the
//! restriction stage and must not publish it.

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::text::TextRange;
use arkts_lsp_test_support::snapshot::{DEFAULT_URI, empty_project, snapshot_for};

const SOURCE: &str = "\
interface I { a: number; }
const untyped = { a: 1 };
const typed: I = { a: 1 };
";

const MESSAGE: &str = "Object literal must correspond to some explicitly declared class or interface (arkts-no-untyped-obj-literals)";

fn snapshot() -> AnalysisSnapshot {
    snapshot_for(
        empty_project("untyped-object-literals"),
        DEFAULT_URI,
        SOURCE,
    )
}

fn untyped_literal_start() -> u32 {
    SOURCE.find("{ a: 1 };\nconst typed").expect("literal") as u32
}

#[test]
fn lsp_and_check_publish_the_same_untyped_object_literal() {
    let snapshot = snapshot();
    let lsp = internal_diagnostics(&snapshot, DEFAULT_URI);
    let file_id = snapshot.file_id(DEFAULT_URI).expect("open file id");
    let check = check_diagnostics(&snapshot, file_id, CheckProfile::Full);

    let expected_range = TextRange::new(
        untyped_literal_start().into(),
        (untyped_literal_start() + "{ a: 1 }".len() as u32).into(),
    );
    let expected = Diagnostic::new(
        DiagnosticCode::RestrictionUntypedObjectLiteral,
        Severity::Error,
        expected_range,
        MESSAGE,
    );
    assert_eq!(lsp, vec![expected.clone()], "the LSP report");
    assert_eq!(check, vec![expected], "the check pipeline report");
}

/// The `arkts-no-untyped-obj-literals` reports `source` produces through the
/// LSP edge.
fn untyped_reports(source: &str) -> Vec<Diagnostic> {
    let snapshot = snapshot_for(
        empty_project("untyped-object-literals-arkui"),
        DEFAULT_URI,
        source,
    );
    internal_diagnostics(&snapshot, DEFAULT_URI)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::RestrictionUntypedObjectLiteral)
        .collect()
}

/// The ArkUI attribute chain an `@Extend` body spells is a shape the file's
/// lowering does not model: the receiver is implied by the decorator, so the
/// statement it leaves behind is the chain's argument. A literal there is not a
/// value the source wrote in a value position, and the reference accepts it, so
/// the walk must stay silent.
#[test]
fn an_extend_body_attribute_literal_is_silent() {
    let source = "\
@Extend(Row)
function listItemStyle() {
  .padding({
    top: 5,
    right: 10,
    bottom: 5,
    left: 10
  })
  .backgroundColor(Color.White);
}
";
    let reported = untyped_reports(source);
    assert!(
        reported.is_empty(),
        "the @Extend attribute literal keeps the chain's receiver: {reported:#?}"
    );
}

#[test]
fn an_animatable_extend_body_attribute_literal_is_silent() {
    let source = "\
@AnimatableExtend(Text)
function textStyle() {
  .padding({ top: 5 });
}
";
    let reported = untyped_reports(source);
    assert!(
        reported.is_empty(),
        "the chain residue is the first argument this lowering keeps: {reported:#?}"
    );
}

/// A global `@Styles` function is a lowered body (a struct's `@Styles` member
/// is not), so it proves both halves at once: the chain residue is silent while
/// the body's own declarator still reports.
#[test]
fn a_global_styles_body_is_walked_but_its_chain_literal_is_silent() {
    let source = "\
@Styles
function cardStyle() {
  const spacing = { top: 5 };
  .padding({ bottom: 2 })
}
";
    let reported = untyped_reports(source);
    assert_eq!(
        reported.len(),
        1,
        "only the declarator reports: {reported:#?}"
    );
    let literal = source.find("{ top: 5 }").expect("literal") as u32;
    assert_eq!(reported[0].range.start(), literal.into(), "{reported:#?}");
}

/// The silence is scoped to the chain residue: a declarator inside the same
/// `@Extend` body still reports its untyped literal.
#[test]
fn an_untyped_declarator_inside_an_extend_body_still_reports() {
    let source = "\
@Extend(Row)
function listItemStyle() {
  const spacing = { top: 5 };
  .padding(spacing);
}
";
    let reported = untyped_reports(source);
    assert_eq!(reported.len(), 1, "{reported:#?}");
    let literal = source.find("{ top: 5 }").expect("literal") as u32;
    assert_eq!(reported[0].range.start(), literal.into(), "{reported:#?}");
}

/// A parenthesized literal *is* a value position, so the statement keeps the
/// ordinary "no context" walk and reports.
#[test]
fn a_parenthesized_literal_statement_still_reports() {
    let source = "\
function f() {
  ({ a: 1 });
}
";
    let reported = untyped_reports(source);
    assert_eq!(reported.len(), 1, "{reported:#?}");
}

/// A literal nested inside the chain argument carries the argument's (unknown)
/// context, so the whole residue stays silent.
#[test]
fn a_nested_literal_inside_the_chain_argument_is_silent() {
    let source = "\
@Extend(Row)
function nested() {
  .border({ width: { bottom: 1 } })
}
";
    let reported = untyped_reports(source);
    assert!(reported.is_empty(), "{reported:#?}");
}

/// The chain's argument does not launder a callable body: an untyped declarator
/// inside the arrow still has no context and reports.
#[test]
fn an_untyped_literal_inside_a_chain_argument_callable_still_reports() {
    let source = "\
@Extend(Button)
function arrowStyle() {
  .onClick(() => {
    const o = { a: 1 };
  })
}
";
    let reported = untyped_reports(source);
    assert_eq!(reported.len(), 1, "{reported:#?}");
}

/// Known boundary: a parenthesized chain argument lowers to the same
/// `Paren(Object)` statement shape as the value-position statement `({ … });`,
/// which must report, so the two stay indistinguishable at this layer.
#[test]
fn a_parenthesized_chain_argument_still_reports() {
    let source = "\
@Extend(Row)
function parenStyle() {
  .padding(({ top: 5 }))
}
";
    let reported = untyped_reports(source);
    assert_eq!(reported.len(), 1, "{reported:#?}");
}

#[test]
fn the_restriction_is_full_profile_only() {
    let snapshot = snapshot();
    let file_id = snapshot.file_id(DEFAULT_URI).expect("open file id");
    let semantic = check_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    assert!(
        semantic
            .iter()
            .all(|diagnostic| diagnostic.code != DiagnosticCode::RestrictionUntypedObjectLiteral),
        "Semantic stops before the restriction stage: {semantic:?}"
    );
    let full = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    assert_eq!(
        full.iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::RestrictionUntypedObjectLiteral)
            .count(),
        1,
        "Full publishes exactly the untyped literal: {full:?}"
    );
}
