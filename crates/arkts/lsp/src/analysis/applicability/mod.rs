//! Consumer side of SDK API applicability.
//!
//! The facts and the project-context verdict live in
//! [`crate::analysis::sdk_surface::applicability`]: `ApplicabilityContext`,
//! `DeclarationApplicability`, the three SDK boundaries, the device set and
//! the atomic-service rule. This module is the **one owner** of what a
//! consumer (completion, hover, signature help and the shared check pipeline)
//! does with that answer:
//!
//! * which candidates are offered, kept and annotated, or excluded;
//! * the stable rule numbers, severities, messages and the human-readable
//!   reasons a hover or a completion detail shows;
//! * the use-site facts a diagnostic is produced from, including the
//!   protection/guard reach read from the real use position.
//!
//! # Why the rule lives here
//!
//! Feature modules (`features/completion.rs`, `hover.rs`, …) project protocol
//! types. If each decided for itself that `Conditional` should stay or that a
//! warning-level compatibility risk is a warning diagnostic, the same answer
//! would reach two features with two policies. [`CandidateVerdict`] and
//! [`DiagnosticFacts`] are that single policy; a feature only maps the POD onto
//! its protocol fields. The diagnostics walker itself is here rather than in
//! `analysis::ty::diagnostics` because it needs the module graph, the SDK
//! surface and the project context — the type stage deliberately consumes one
//! `ParseOutput` and no cross-file inputs.
//!
//! # The decidable envelope
//!
//! A session exists only when the file belongs to a project module and
//! [`ApplicabilityContext::has_blocking_problem`] is false. A detached buffer,
//! a project with no product facts, or an unreadable SDK level therefore
//! produces **no** filtering, no annotation and no diagnostic. Silence is the
//! only honest answer there: the issue forbids inventing a definite "not
//! available" from missing facts. A *declaration* whose own annotations are
//! unknown is different — the context is decidable, so it stays a candidate
//! and is reported as [`CandidateVerdict::Unknown`], never excluded.
//!
//! # Cache and identity
//!
//! Evaluation goes through the snapshot's [`ApplicabilityCache`], whose key is
//! the context id plus the declaration identity plus the protection
//! fingerprint. A snapshot belongs to one configuration generation, so a
//! product/target/SDK/device/bundleType switch produces a new snapshot and can
//! never observe an answer computed for the previous context; a cold and a hot
//! request over the same snapshot share the one cached value.

pub mod diagnostics;
mod protect;
mod render;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hapx_project::config::SelectionRequest;

use crate::analysis::sdk_surface::{
    ApplicabilityContext, ApplicabilityVerdict, DeclarationApplicability, ProtectionFacts,
    SurfaceDecl,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::text::TextRange;

pub use protect::protection_facts_at;
pub use render::{candidate_note, hover_section, reason_lines};

/// Which policy a declaration or a declaration group receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateVerdict {
    /// Every fact is known and the declaration is usable everywhere selected.
    Available,
    /// Usable under a stated condition (warning-level compatibility risk, a
    /// guard, a partially supported device set, or an atomic-service runtime
    /// start above the minimum runtime).
    Conditional,
    /// Proved unusable in this context; completion excludes it by default.
    Excluded,
    /// The declaration's own facts cannot decide. Kept, never excluded.
    Unknown,
}

impl CandidateVerdict {
    fn of(verdict: ApplicabilityVerdict) -> CandidateVerdict {
        match verdict {
            ApplicabilityVerdict::Available => CandidateVerdict::Available,
            ApplicabilityVerdict::Conditional => CandidateVerdict::Conditional,
            ApplicabilityVerdict::NotAvailable => CandidateVerdict::Excluded,
            ApplicabilityVerdict::Unknown => CandidateVerdict::Unknown,
        }
    }

    /// Whether a completion list drops the candidate by default.
    pub fn is_excluded(self) -> bool {
        self == CandidateVerdict::Excluded
    }
}

/// The consumer policy for one declaration (or a merged declaration group).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateFacts {
    pub verdict: CandidateVerdict,
    /// Concise human-readable reasons (since, device, atomic service,
    /// compatibility and model requirements) for a detail/hover note.
    pub notes: Vec<String>,
    /// Declaration sites the verdict was computed from, in evaluation order.
    /// Resolve re-reads exactly these identities under the current context.
    pub sites: Vec<DeclSite>,
    /// The per-declaration answers the verdict was combined from. Diagnostics
    /// read the dimensions (compile, device, atomic service, compatibility)
    /// from here instead of re-deriving them from rendered notes.
    pub answers: Vec<Arc<DeclarationApplicability>>,
}

/// A declaration's stable site identity: its declaring file and its own name
/// token. The pair is what [`SdkSurface::declaration_at`] re-reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeclSite {
    pub path: PathBuf,
    pub name_range: TextRange,
}

impl DeclSite {
    pub fn of(declaration: &SurfaceDecl) -> DeclSite {
        DeclSite {
            path: declaration.module.path.clone(),
            name_range: declaration.name_range,
        }
    }
}

/// The project-context facts for `path`, or `None` when the file has no module
/// context or the project declares no products.
///
/// This is the one construction rule: the session below adds the decidable
/// check, and the diagnostics result-id projection reads the id from here so
/// the two cannot drift.
pub fn context_for_path(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    selection: &SelectionRequest,
) -> Option<ApplicabilityContext> {
    let module = snapshot.project.module_for_file(path)?;
    if snapshot.project.products.is_empty() {
        return None;
    }
    Some(ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        &module.name,
        selection,
    ))
}

/// One request's applicability context and its access to the project-owned
/// cache.
pub struct ApplicabilitySession<'a, 'g> {
    snapshot: &'a AnalysisSnapshot,
    semantics: Semantics<'a, 'g>,
    module: String,
    context: ApplicabilityContext,
}

impl<'a, 'g> ApplicabilitySession<'a, 'g> {
    /// The session for `path` in `snapshot`, or `None` for a detached buffer
    /// and for a context whose facts cannot decide (see the module docs).
    pub fn new(
        snapshot: &'a AnalysisSnapshot,
        semantics: Semantics<'a, 'g>,
        path: &Path,
        selection: &SelectionRequest,
    ) -> Option<ApplicabilitySession<'a, 'g>> {
        let context = context_for_path(snapshot, path, selection)?;
        let module = context.module.clone();
        if context.has_blocking_problem() {
            return None;
        }
        Some(ApplicabilitySession {
            snapshot,
            semantics,
            module,
            context,
        })
    }

    /// The session for a snapshot and a file URI's path, building the
    /// semantics over `graph`.
    pub fn for_uri(
        snapshot: &'a AnalysisSnapshot,
        semantics: Semantics<'a, 'g>,
        uri: &str,
        selection: &SelectionRequest,
    ) -> Option<ApplicabilitySession<'a, 'g>> {
        let path = crate::text::uri_to_path(uri)?;
        ApplicabilitySession::new(snapshot, semantics, &path, selection)
    }

    pub fn context(&self) -> &ApplicabilityContext {
        &self.context
    }

    pub fn module(&self) -> &str {
        &self.module
    }

    pub fn semantics(&self) -> &Semantics<'a, 'g> {
        &self.semantics
    }

    pub fn snapshot(&self) -> &'a AnalysisSnapshot {
        self.snapshot
    }

    /// The declaration group a consumer must evaluate: every overload of a
    /// function group, or the declaration itself when the surface publishes no
    /// overload list.
    pub fn overload_group(&self, declaration: &SurfaceDecl) -> Vec<SurfaceDecl> {
        let overloads = self.overload_declarations(declaration);
        if overloads.is_empty() {
            vec![declaration.clone()]
        } else {
            overloads
        }
    }

    /// The declaration group for several resolved sites (ambient/merged
    /// declarations), expanding each site's overloads and deduplicating the
    /// result by stable site identity.
    pub fn overload_groups(&self, declarations: &[SurfaceDecl]) -> Vec<SurfaceDecl> {
        let mut group = Vec::new();
        for declaration in declarations {
            group.extend(self.overload_group(declaration));
        }
        group.sort_by(|left, right| {
            left.module
                .path
                .cmp(&right.module.path)
                .then_with(|| left.name_range.start().cmp(&right.name_range.start()))
        });
        group.dedup_by(|left, right| {
            left.module.path == right.module.path && left.name_range == right.name_range
        });
        group
    }

    /// Every overload declaration of `decl`, in source order (a non-function
    /// declaration answers its own single site).
    pub fn overload_declarations(&self, declaration: &SurfaceDecl) -> Vec<SurfaceDecl> {
        self.semantics
            .surface()
            .overload_annotations(declaration)
            .into_iter()
            .map(|overload| overload.declaration)
            .collect()
    }

    /// Whether `declaration` lives in the SDK's declaration surface.
    pub fn is_sdk_declaration(&self, declaration: &SurfaceDecl) -> bool {
        self.snapshot.sdk.area_of(&declaration.module.path)
            != crate::resolution::sdk::SdkArea::Other
    }

    /// Evaluate one declaration through the snapshot cache.
    pub fn evaluate(
        &self,
        declaration: &SurfaceDecl,
        protection: &ProtectionFacts,
    ) -> Arc<DeclarationApplicability> {
        self.semantics.surface().decl_applicability_cached(
            self.snapshot.applicability_cache(),
            declaration,
            &self.context,
            protection,
        )
    }

    /// Evaluate a merged declaration group and combine the answers.
    ///
    /// The combined policy is deliberately asymmetric: one definitely usable
    /// declaration makes the group usable; exclusion requires **every**
    /// declaration to be unusable. An overload group is never excluded because
    /// one overload is, and never silently allowed because one is — signature
    /// help evaluates each overload separately with this same entry.
    pub fn evaluate_group(
        &self,
        declarations: &[SurfaceDecl],
        protection: &ProtectionFacts,
    ) -> CandidateFacts {
        if declarations.is_empty() {
            return CandidateFacts {
                verdict: CandidateVerdict::Unknown,
                notes: Vec::new(),
                sites: Vec::new(),
                answers: Vec::new(),
            };
        }
        let mut sites = Vec::with_capacity(declarations.len());
        let mut answers = Vec::with_capacity(declarations.len());
        let mut available = false;
        let mut conditional: Option<Vec<String>> = None;
        let mut all_excluded = true;
        let mut notes: Vec<String> = Vec::new();
        for declaration in declarations {
            let answer = self.evaluate(declaration, protection);
            sites.push(DeclSite::of(declaration));
            answers.push(Arc::clone(&answer));
            match CandidateVerdict::of(answer.verdict) {
                CandidateVerdict::Available => {
                    available = true;
                    all_excluded = false;
                }
                CandidateVerdict::Conditional => {
                    all_excluded = false;
                    if conditional.is_none() {
                        conditional = Some(match candidate_note(&answer) {
                            Some(note) => vec![note],
                            None => reason_lines(&answer),
                        });
                    }
                }
                CandidateVerdict::Excluded => {}
                CandidateVerdict::Unknown => {
                    all_excluded = false;
                }
            }
        }
        sites.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.name_range.start().cmp(&right.name_range.start()))
        });
        sites.dedup();
        let verdict = if available {
            CandidateVerdict::Available
        } else if let Some(notes_for_conditional) = &conditional {
            notes = notes_for_conditional.clone();
            CandidateVerdict::Conditional
        } else if all_excluded {
            // Report the first exclusion's reason, so the hover/diagnostic
            // explains why the group is unusable.
            let first = self.evaluate(&declarations[0], protection);
            notes = render::reason_lines(&first);
            CandidateVerdict::Excluded
        } else {
            CandidateVerdict::Unknown
        };
        if verdict == CandidateVerdict::Conditional {
            // Every conditional declaration contributes its requirement, so a
            // merged group never hides a device or atomic-service boundary.
            for declaration in declarations {
                let answer = self.evaluate(declaration, protection);
                if answer.verdict == ApplicabilityVerdict::Conditional {
                    notes.extend(candidate_note(&answer));
                }
            }
            notes.sort();
            notes.dedup();
        }
        CandidateFacts {
            verdict,
            notes,
            sites,
            answers,
        }
    }

    /// The declaration a semantic `DefSite` names (a member's/member group's
    /// own name token), through the facade's declaration reader.
    pub fn declaration_for_def_site(
        &self,
        site: crate::analysis::semantics::DefSite,
    ) -> Option<SurfaceDecl> {
        self.semantics.surface_decl_at(site)
    }

    /// The declaration a site names in the shared surface.
    pub fn declaration_for_site(&self, site: &DeclSite) -> Option<SurfaceDecl> {
        let module = self.semantics.graph().load(&site.path)?;
        self.semantics
            .surface()
            .declaration_at(&module, site.name_range)
    }

    /// The declarations a written name publishes in `module` (a dotted name
    /// walks members), through the surface's one resolution rule.
    pub fn declarations_for_name(
        &self,
        module: &Arc<crate::analysis::module_graph::LoadedModule>,
        name: &str,
    ) -> Vec<SurfaceDecl> {
        self.semantics.surface().resolve_group_in(module, name)
    }

    /// The declarations a published ambient name has.
    pub fn declarations_for_ambient(&self, name: &str) -> Vec<SurfaceDecl> {
        self.semantics.surface().ambient_group(name)
    }

    /// The member declaration a receiver expression names.
    pub fn member_of_expression(
        &self,
        module: &Arc<crate::analysis::module_graph::LoadedModule>,
        text: &str,
        tokens: &[crate::syntax::Token],
        receiver_end: usize,
        name: &str,
    ) -> Option<crate::analysis::sdk_surface::SurfaceMember> {
        self.semantics
            .surface()
            .member_of_expression(module, text, tokens, receiver_end, name)
    }

    /// The declared value type of the expression ending at `receiver_end`.
    pub fn project_expression(
        &self,
        module: &Arc<crate::analysis::module_graph::LoadedModule>,
        text: &str,
        tokens: &[crate::syntax::Token],
        receiver_end: usize,
    ) -> Option<crate::analysis::sdk_surface::ExpressionType> {
        self.semantics
            .surface()
            .project_expression(module, text, tokens, receiver_end)
    }

    /// Resolve a member of a projected surface type, including an unqualified
    /// type produced by inference (`Location` reached through an imported
    /// `geoLocationManager` namespace).
    pub fn member_of_surface_type(
        &self,
        module: &Arc<crate::analysis::module_graph::LoadedModule>,
        ty: &crate::analysis::sdk_surface::SurfaceType,
        member: &str,
    ) -> Option<crate::analysis::sdk_surface::SurfaceMember> {
        if let crate::analysis::sdk_surface::SurfaceType::Union(parts) = ty {
            let mut non_nullish = parts.iter().filter(|part| !match part {
                crate::analysis::sdk_surface::SurfaceType::Missing => true,
                crate::analysis::sdk_surface::SurfaceType::Name { path, args } => {
                    args.is_empty()
                        && path.len() == 1
                        && matches!(path[0].as_str(), "null" | "undefined")
                }
                _ => false,
            });
            if let (Some(only), None) = (non_nullish.next(), non_nullish.next()) {
                return self.member_of_surface_type(module, only, member);
            }
        }
        let surface = self.semantics.surface();
        if let Some(found) = surface.member_of_type(module, ty, member) {
            return Some(found);
        }
        let crate::analysis::sdk_surface::SurfaceType::Name { path, .. } = ty else {
            return None;
        };
        if path.len() != 1 {
            return None;
        }
        let ambient = surface.ambient_group(&path[0]);
        if let Some(found) = surface.members_of_group(&ambient).member(member).cloned() {
            return Some(found);
        }
        for item in &module.tree.items {
            if item.kind != crate::syntax::ast::ItemKind::Namespace {
                continue;
            }
            let Some(ns) = item.name.as_deref() else {
                continue;
            };
            let qualified = format!("{ns}.{}", path[0]);
            let declarations = surface.resolve_group_in(module, &qualified);
            if let Some(found) = surface
                .members_of_group(&declarations)
                .member(member)
                .cloned()
            {
                return Some(found);
            }
        }
        module.tree.imports.iter().find_map(|binding| {
            let qualified = format!("{}.{}", binding.binding, path[0]);
            let qualified_declarations = surface.resolve_group_in(module, &qualified);
            if let Some(found) = surface
                .members_of_group(&qualified_declarations)
                .member(member)
                .cloned()
            {
                return Some(found);
            }
            let imported = surface.resolve_group_in(module, &binding.binding);
            let members = surface.members_of_group(&imported);
            let nested = members.member(&path[0])?;
            surface
                .member_of_type(&nested.declaration.module, &nested.ty, member)
                .or_else(|| {
                    surface
                        .members_of_group(std::slice::from_ref(&nested.declaration))
                        .member(member)
                        .cloned()
                })
        })
    }
}
