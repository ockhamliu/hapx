//! The member-access rule.
//!
//! A property access reads one member off the type its receiver denotes. When
//! that type's member set is known **in full** and does not carry the name, the
//! reference reports one diagnostic on the member's own token:
//!
//! ```text
//! const o = { a: 1 };
//! o.b;                 // 2339: Property 'b' does not exist on type '{ a: number; }'.
//! o?.b;                // the optional spelling reports the same record
//! ```
//!
//! Before this rule the checker had no member check for an **expression**
//! receiver at all: `analysis::infer` already interned the missing property of a
//! known object literal as the recovery `Error` — the display half of the same
//! fact — but never published a diagnostic, so the typo was silent in every
//! profile while the same typo at a *name* position was already reported
//!  and at a qualified **type** name.
//!
//! # The verdict is not computed here
//!
//! [`crate::analysis::member_lookup::lookup`] is the crate's one answer to "does
//! this receiver's member set carry the name?", and it is the reason this rule
//! and the editor's own member read cannot disagree: the checker and
//! [`crate::analysis::infer`] both consume it, so there is exactly one
//! member-existence rule in the repository. This module owns only the two
//! things a report needs on top of the verdict — the **anchor** and the
//! **message** — and the walk arm that asks the question.
//!
//! The verdict's `Indeterminate` is this rule's silence, and
//! [`member_lookup::MEMBER_COVERAGE`](crate::analysis::member_lookup::MEMBER_COVERAGE)
//! is the list of receiver shapes that stay silent (a named type's members,
//! unions, intersections, conditionals, `unknown`, `never`/`void`/`null`/
//! `undefined` and `any`). also made primitive, literal and `object`
//! receivers reportable: their surface is the whole pinned wrapper interface
//! plus `Object.prototype`, so a name outside it is the reference's TS 2339
//! (`n.length`), while a declared-but-unmodelled name stays silence. That
//! closure is **program-dependent**: a project `interface String`/`Object`/…
//! (script/global, `declare global`, or a project `.d.ets`) merges into the
//! built-in and makes the name legal, so the rule suppresses the report for
//! every surface the program may augment
//! ([`crate::analysis::BuiltinAugmentations`]).
//! requires every other shape to fail closed, and the module docs say so rather
//! than leaving the boundary to be inferred.
//!
//! # Anchor
//!
//! The reference anchors on the member name token alone — `[22,23)` for the `b`
//! of `o.b`, not the whole access. The lowered
//! [`crate::analysis::body::Expr::Member`] carries the name's **text** but not
//! its range (unlike an object literal member, which lowers a `name_range`
//! because the reference anchors an excess-property report there), so the token
//! is recovered from the access node's own text, exactly the way the qualified
//! type-name rule recovers its segments from the type node's text
//! ([`super::qualified`]). The reading is right by construction: a member
//! access's range ends at its name token, so the name is the node text's final
//! identifier run — and the run must **end at the range's end**, **equal the
//! lowered name**, and be **preceded by the `.` of the access** (a `?.` leaves
//! its `.` last). Anything else — a private `#field`, a computed or quoted
//! spelling, a run the lowering did not produce — is refused rather than
//! anchored, and an unanchored access reports nothing.
//!
//! # Message
//!
//! `Property '<name>' does not exist on type '<receiver>'.` The receiver goes
//! through this stage's own message renderer ([`Context::render_ty`], the same
//! one the 2322/2345/2741 messages use), **not** through
//! [`TyInterner::display`](crate::analysis::ty::TyInterner::display): the two
//! renderers differ in exactly this shape, because the reference spells an
//! object literal's properties with a trailing semicolon (`{ a: number; }`, the
//! spelling the pinned compiler's records and the oracle baseline both carry)
//! while the interner's display is the type-facing `{ a: number }`. A renderer
//! that cannot answer faithfully answers `None`, and this rule reads that as
//! "suppress the report" — the same convention the assignability messages use,
//! and the reason a truncated or unmodellable receiver can never publish a
//! message the reference would not print.
//!
//! # Precedence and duplication
//!
//! One report per access, in traversal order; the pipeline's
//! [`finalize`](crate::analysis::diagnostics::finalize) keeps the sort and the
//! dedupe. The rule never suppresses another and is never suppressed by one:
//! the access's own *type* is already the recovery `Error` (`member_ty` answers
//! it for a missing literal property), and the assignability guards refuse to
//! relate a recovery type, so `const n: number = o.b;` is the 2339 alone rather
//! than a 2339 plus a fabricated 2322. A chained access reports once per
//! provable level: `o.a.c` names the missing `c` on `{ b: number; }` and stops,
//! because the access's own interned type is `Error`, which is
//! `Indeterminate` — the reference behaves the same way (probed).

use crate::analysis::body::ExprId;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::member_lookup::{MemberLookup, builtin_surface_of, lookup};
use crate::text::TextRange;

use super::Context;

impl Context<'_> {
    /// Report TS 2339 for `id`, a member access whose receiver's member set is
    /// provably complete and does not carry the name.
    ///
    /// Called from the body walk for every lowered
    /// [`crate::analysis::body::Expr::Member`]. Nothing here reads the
    /// filesystem, the provider or the module graph: the receiver's interned
    /// type, the access's range and the file's own text are all the stage
    /// already holds (roadmap `R1-NO-QUERY-IO`).
    pub(super) fn check_member_exists(
        &self,
        index: usize,
        id: ExprId,
        object: ExprId,
        name: Option<&str>,
        out: &mut Vec<Diagnostic>,
    ) {
        // The receiver type the message names. Taken from the receiver
        // expression, never from the access itself (whose type is already the
        // recovery `Error` this report produced).
        let Some(receiver) = self.expr_ty(index, object) else {
            return;
        };
        // The closed pinned surface is complete only while the program cannot
        // extend a built-in interface: a project `interface String { foo }`
        // (script/global, `declare global`, or another `.d.ets`) is TypeScript
        // declaration merging, so `s.foo` is legal and a 2339 here would be the
        // false positive this verdict must never emit. Only the **names** the
        // augmentation adds are suppressed — `s.zzz` still reports — and an
        // index signature/heritage or an incomplete fact fails the surface
        // closed. See [`crate::analysis::BuiltinAugmentations`].
        if lookup(self.types, Some(receiver), name) != MemberLookup::DefinitelyMissing {
            return;
        }
        // The project fact is asked only now — a real absence of a
        // primitive/literal/`object` name — so a file that reports none never
        // pays for its build. `None` is the harness case: no project means the
        // pinned surface is the whole one.
        if let Some(surface) = builtin_surface_of(self.types, receiver)
            && let Some(name) = name
            && let Some(source) = self.augmentations
            && source.augmentations().may_declare(surface, name)
        {
            return;
        }
        let name = name.unwrap_or_default();
        let (Some(range), Some(anchor)) = (
            self.expr_range(index, id),
            self.member_anchor(index, id, name),
        ) else {
            return;
        };
        // A zero-length name cannot anchor a report; the lowering never builds
        // one, and the guard keeps a malformed HIR from producing an anchor that
        // is not a token.
        if name.is_empty() || range.start() > anchor.end() || anchor.end() > range.end() {
            return;
        }
        // Faithful rendering or nothing: `None` means this stage cannot spell
        // the receiver the way the reference does, and a report with an
        // unreferenceable message is worse than no report.
        let Some(receiver_text) = self.render_ty(receiver, false) else {
            return;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypePropertyDoesNotExist,
            Severity::Error,
            anchor,
            format!("Property '{name}' does not exist on type '{receiver_text}'."),
        ));
    }

    /// The member name token of the access at `id`: the final identifier run of
    /// the node's own text, required to end at the range's end, to equal the
    /// lowered `name`, and to be introduced by the access's `.`. `None` for any
    /// other shape.
    fn member_anchor(&self, index: usize, id: ExprId, name: &str) -> Option<TextRange> {
        let range = self.expr_range(index, id)?;
        let start = u32::from(range.start()) as usize;
        let end = u32::from(range.end()) as usize;
        let text = self.source.get(start..end)?;
        // Trailing identifier run of the node text.
        let offset = text.len().checked_sub(name.len())?;
        if &text[offset..] != name {
            return None;
        }
        // The byte before the name must be the `.` of the access (`a.b`, `a?.b`
        // both end their qualifier in a dot); a `[`/`(`/whitespace/quote means
        // the node text is not the shape this anchor reads.
        if !text.get(..offset)?.trim_end().ends_with('.') {
            return None;
        }
        // The name must be one whole token: the character before it must not
        // continue an identifier, or the run started inside a longer one.
        let (base, _) = text.split_at(offset);
        if base
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            return None;
        }
        let start = (start + offset) as u32;
        Some(TextRange::new(
            start.into(),
            (start + name.len() as u32).into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::diagnostics::type_diagnostics;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn reports(source: &str) -> Vec<Diagnostic> {
        type_diagnostics(&parse_with_config(source, ParseConfig::arkts()))
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
            .collect()
    }

    fn range_of(source: &str, needle: &str) -> TextRange {
        let start = source.rfind(needle).expect("the needle is in the source") as u32;
        TextRange::new(start.into(), (start + needle.len() as u32).into())
    }

    #[test]
    fn a_missing_property_of_a_known_literal_reports_at_the_name() {
        let source = "const o = { a: 1 };\no.b;\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "Property 'b' does not exist on type '{ a: number; }'."
        );
        assert_eq!(
            diagnostics[0].range,
            range_of(source, "b"),
            "name token only"
        );
    }

    #[test]
    fn a_present_property_is_silent() {
        let source = "const o = { a: 1 };\no.a;\n";
        assert!(reports(source).is_empty());
    }

    #[test]
    fn optional_access_reports_the_same_record() {
        let source = "const o = { a: 1 };\no?.b;\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].range, range_of(source, "b"));
    }

    #[test]
    fn a_chained_access_reports_once_per_provable_level() {
        let source = "const o = { a: { b: 1 } };\no.a.c;\n";
        let diagnostics = reports(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "Property 'c' does not exist on type '{ b: number; }'."
        );
        assert_eq!(diagnostics[0].range, range_of(source, "c"));
    }

    #[test]
    fn a_missing_member_used_as_a_value_is_the_only_report() {
        // The access's own interned type is the recovery `Error`, and the
        // assignability guards refuse to relate a recovery type, so the 2339
        // stands alone instead of pairing with a fabricated 2322.
        let source = "const o = { a: 1 };\nconst n: number = o.b;\n";
        let all = type_diagnostics(&parse_with_config(source, ParseConfig::arkts()));
        let mine: Vec<&Diagnostic> = all
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
            .collect();
        assert_eq!(mine.len(), 1, "{all:?}");
        assert_eq!(
            all.len(),
            1,
            "no other rule fires on the recovery type: {all:?}"
        );
    }
}
