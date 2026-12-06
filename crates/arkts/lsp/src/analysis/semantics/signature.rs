//! Signature answers: the call shapes a member's declaration states.
//!
//! The rule is the declaration-driven surface's
//! ([`crate::analysis::sdk_surface::SdkSurface::call_signatures_of_decl`]): every
//! overload of a method or function in source order, the call signatures of an
//! interface an annotated value names, a class's declared constructors, and the
//! function type a property's annotation writes. The facade only locates the
//! member's declaration by its own name token and hands the surface's answer
//! back as POD — it never re-lexes a signature text or formats one itself.
//!
//! The answer is fail-closed in the same way as the other queries: a member
//! whose declaration states no callable signature this model can prove answers
//! [`Signatures::Absent`] with an explicit reason. The underlying query returns
//! `None` both for "not callable" and for "annotation not resolvable", so the
//! facade publishes that uncertainty as [`Absent::UnknownType`] rather than
//! claiming either.

use super::def::{Absent, PARTIAL_UNLOCATED_DECLARATION};
use super::members::Member;
use super::{Degradation, Semantics, SurfaceType};

/// What a signature query proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signatures {
    /// The member's call signatures, in source order.
    Set(SignatureSet),
    /// The model cannot name a signature, with the reason.
    Absent(Absent),
}

/// The call signatures one member offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureSet {
    signatures: Box<[Signature]>,
    complete: bool,
    degraded: Box<[Degradation]>,
}

impl SignatureSet {
    /// Every declared signature, in source order.
    pub fn signatures(&self) -> &[Signature] {
        &self.signatures
    }

    /// Whether every signature (and every resolved base) was read from a
    /// declaration with no degradation.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The degradations that made the answer incomplete, in traversal order.
    pub fn degraded(&self) -> &[Degradation] {
        &self.degraded
    }
}

/// One declared call signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    label: String,
    declaration_label: String,
    parameters: Box<[SignatureParameter]>,
    return_type: Option<String>,
    has_body: bool,
    type_parameters: Box<[String]>,
}

impl Signature {
    /// The rendered signature including the declared return type
    /// (`run(x: number): string`).
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The declaration's header from its name through the parameter list's
    /// closing `)`, without the return type (`run(x: number)`). A consumer
    /// that must not print a return type — signature help's overload header —
    /// reads this instead of trimming [`label`](Self::label).
    pub fn declaration_label(&self) -> &str {
        &self.declaration_label
    }

    /// One entry per declared parameter, in source order.
    pub fn parameters(&self) -> &[SignatureParameter] {
        &self.parameters
    }

    /// The declared return type as written, or `None` when the declaration
    /// states none (constructors, untyped members).
    pub fn return_type(&self) -> Option<&str> {
        self.return_type.as_deref()
    }

    /// Whether the declaration carried a body. A bodyless declaration is an
    /// overload signature a caller may select; a body is the implementation.
    pub fn has_body(&self) -> bool {
        self.has_body
    }

    /// The callable's own declared type-parameter names (`<T, U>`), in source
    /// order.
    pub fn type_parameters(&self) -> &[String] {
        &self.type_parameters
    }
}

/// One declared parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureParameter {
    label: String,
    optional: bool,
    rest: bool,
    default: Option<String>,
    ty: SurfaceType,
}

impl SignatureParameter {
    /// The parameter as declared, collapsed to one line (`value: number`,
    /// `a?: string`, `...args: any[]`).
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether the declaration marks it optional (`?`) or gives it a default.
    pub fn optional(&self) -> bool {
        self.optional
    }

    /// Whether it is a `...` rest parameter.
    pub fn rest(&self) -> bool {
        self.rest
    }

    /// The declared initializer, when it has one.
    pub fn default(&self) -> Option<&str> {
        self.default.as_deref()
    }

    /// The parameter's declared type as read from its callable declaration.
    pub fn ty(&self) -> &SurfaceType {
        &self.ty
    }
}

/// Merge one declaration group's signature answers with the surface's
/// `call_signatures_of_group` rule: every signature once, in declaration order,
/// a declaration that states no callable shape skipped (rather than making the
/// answer incomplete), and `complete` reflecting only the degradations the
/// readable declarations reported.
fn merge_group_signatures(answers: impl IntoIterator<Item = Signatures>) -> Option<Signatures> {
    let mut signatures: Vec<Signature> = Vec::new();
    let mut degraded: Vec<Degradation> = Vec::new();
    for answer in answers {
        if let Signatures::Set(set) = answer {
            for signature in set.signatures().iter().cloned() {
                if !signatures.contains(&signature) {
                    signatures.push(signature);
                }
            }
            degraded.extend(set.degraded().iter().cloned());
        }
    }
    if signatures.is_empty() {
        return None;
    }
    Some(Signatures::Set(SignatureSet {
        signatures: signatures.into_boxed_slice(),
        complete: degraded.is_empty(),
        degraded: degraded.into_boxed_slice(),
    }))
}

impl Semantics<'_, '_> {
    /// The call signatures `member` declares or names.
    ///
    /// A handle from another generation is [`Absent::Stale`]; a member whose
    /// declaration the surface cannot locate answers
    /// [`Absent::Partial`] with
    /// [`PARTIAL_UNLOCATED_DECLARATION`](super::PARTIAL_UNLOCATED_DECLARATION).
    /// A declaration that states no callable signature the model can prove
    /// answers [`Absent::UnknownType`] — the query does not distinguish "not
    /// callable" from "annotation not resolvable", and picking either would be
    /// a fabricated claim.
    pub fn signature_of(&self, member: &Member) -> Signatures {
        if member.version() != self.version() {
            return Signatures::Absent(Absent::Stale);
        }
        let Some(declaration) = self.surface_decl_at(member.site()) else {
            return Signatures::Absent(Absent::Partial(PARTIAL_UNLOCATED_DECLARATION));
        };
        let surface = self.surface();
        let Some(answer) = surface.call_signatures_of_decl(&declaration) else {
            return Signatures::Absent(Absent::UnknownType);
        };
        let signatures: Box<[Signature]> = answer
            .signatures
            .into_iter()
            .map(|signature| Signature {
                label: signature.label,
                declaration_label: signature.declaration_label,
                parameters: signature
                    .parameters
                    .into_iter()
                    .map(|parameter| SignatureParameter {
                        label: parameter.label,
                        optional: parameter.optional,
                        rest: parameter.rest,
                        default: parameter.default,
                        ty: parameter.ty,
                    })
                    .collect(),
                return_type: signature.return_type,
                has_body: signature.has_body,
                type_parameters: signature.type_parameters.into_boxed_slice(),
            })
            .collect();
        Signatures::Set(SignatureSet {
            signatures,
            complete: answer.complete,
            degraded: answer.degraded.into_boxed_slice(),
        })
    }

    /// The call signatures of the declaration group `callee` names in
    /// `module`, read through [`signature_of`](Self::signature_of) once per
    /// declaration.
    ///
    /// This is the facade's callee-shaped signature entry: signature help has a
    /// written name (an ambient value, an imported function), not a member
    /// handle, so the facade resolves the group with the surface's one
    /// name→declaration rule and then asks the member query for each
    /// declaration. The merge is the surface's own rule — every signature in
    /// source order, duplicates once, any degradation making the answer
    /// incomplete — not a second model. `None` when the group is empty or no
    /// declaration states a callable shape.
    pub fn signatures_of_callee(
        &self,
        module: &std::sync::Arc<crate::analysis::module_graph::LoadedModule>,
        callee: &str,
    ) -> Option<Signatures> {
        let surface = self.surface();
        let declarations = surface.resolve_group_in(module, callee);
        if declarations.is_empty() {
            return None;
        }
        let answers = declarations.iter().filter_map(|declaration| {
            // A declaration the surface cannot locate is skipped exactly as
            // `call_signatures_of_group` skips it; it does not make the answer
            // incomplete by itself.
            let site = self.surface_site(declaration)?;
            let member = Member::new(
                site,
                declaration.name.clone().unwrap_or_default(),
                declaration.kind,
                declaration.headline.clone(),
                false,
                false,
                self.version(),
            );
            Some(self.signature_of(&member))
        });
        merge_group_signatures(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::semantics::{Absent, Signature, Signatures};

    fn signature(label: &str) -> Signature {
        Signature {
            label: label.to_string(),
            declaration_label: label.to_string(),
            parameters: Box::new([]),
            return_type: None,
            has_body: false,
            type_parameters: Box::new([]),
        }
    }

    fn set(label: &str, degraded: Vec<Degradation>) -> Signatures {
        Signatures::Set(SignatureSet {
            signatures: vec![signature(label)].into_boxed_slice(),
            complete: degraded.is_empty(),
            degraded: degraded.into_boxed_slice(),
        })
    }

    #[test]
    fn a_non_callable_group_member_is_skipped_without_marking_incomplete() {
        let merged = merge_group_signatures([
            set("pick(value: string): string", Vec::new()),
            Signatures::Absent(Absent::UnknownType),
        ])
        .expect("one callable declaration answers");
        match merged {
            Signatures::Set(set) => {
                assert_eq!(set.signatures().len(), 1);
                assert!(
                    set.complete(),
                    "a non-callable declaration is skipped, not a degradation"
                );
            }
            other => panic!("a callable declaration answers a set: {other:?}"),
        }
    }

    #[test]
    fn a_degraded_group_member_makes_the_answer_incomplete() {
        let merged = merge_group_signatures([
            set("pick(value: string): string", Vec::new()),
            set(
                "pick(value: number): number",
                vec![Degradation::UnresolvedType],
            ),
        ])
        .expect("one callable declaration answers");
        match merged {
            Signatures::Set(set) => {
                assert_eq!(set.signatures().len(), 2);
                assert!(!set.complete(), "the degraded declaration is reported");
            }
            other => panic!("a callable declaration answers a set: {other:?}"),
        }
    }
}
