//! ArkUI decorator rules used by S7b.
//!
//! `no-prop-link-objectlink-in-entry` is purely declaration-shaped. The
//! `state-property-no-any-type` rule uses the declaration surface's member
//! type and only becomes active from API 9, matching `ace-server`.

use crate::analysis::arkui::{ComponentDeclKind, ComponentMemberKind};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::semantics::{DefSite, MemberLookup, MemberType, Members, Semantics};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::FileId;
use crate::syntax::ParseOutput;

const ENTRY_DECORATOR: &str = "Entry";
const STATE_DECORATOR: &str = "State";
const ENTRY_MEMBER_DECORATORS: &[&str] = &["Prop", "Link", "ObjectLink"];

/// Run the decorator rules over one ArkUI-enabled parse.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    config: crate::syntax::ParseConfig,
    compile_sdk_level: Option<u32>,
) -> Vec<Diagnostic> {
    let hir = snapshot.arkui_hir_of_output(parsed, config);
    diagnostics_from_hir(
        &hir,
        file_id,
        parsed,
        &snapshot.semantics(),
        compile_sdk_level,
    )
}

/// Run the decorator rules over an ArkUI HIR already shared by the pipeline.
pub(crate) fn diagnostics_from_hir(
    hir: &crate::analysis::arkui::ArkUiHir,
    file_id: FileId,
    parsed: &ParseOutput,
    semantics: &Semantics<'_, '_>,
    compile_sdk_level: Option<u32>,
) -> Vec<Diagnostic> {
    let source = parsed.green.text();
    let mut out = Vec::new();
    for declaration in &hir.metadata {
        if declaration.kind != ComponentDeclKind::Struct {
            continue;
        }
        let is_entry = declaration.has_decorator(ENTRY_DECORATOR);
        let mut members = None;
        for field in declaration
            .members
            .iter()
            .filter(|member| member.kind == ComponentMemberKind::Field)
        {
            if is_entry {
                for decorator in field
                    .decorators
                    .iter()
                    .filter(|decorator| ENTRY_MEMBER_DECORATORS.contains(&decorator.name.as_str()))
                {
                    out.push(Diagnostic::new(
                        DiagnosticCode::ArkUiDisallowDecoratorInEntry,
                        Severity::Warning,
                        decorator.range,
                        format!(
                            "The '@Entry' component '{}' cannot have the '@{}' property '{}'.",
                            declaration.name.as_deref().unwrap_or_default(),
                            decorator.name,
                            field.name.as_deref().unwrap_or_default()
                        ),
                    ));
                }
            }
            if compile_sdk_level.is_some_and(|level| level >= 9)
                && field
                    .decorators
                    .iter()
                    .any(|decorator| decorator.name == STATE_DECORATOR)
                && {
                    let members = members.get_or_insert_with(|| {
                        semantics.members_of_site(DefSite {
                            file: file_id,
                            name_range: declaration.name_range,
                        })
                    });
                    state_property_is_any(
                        semantics,
                        members,
                        field.name.as_deref(),
                        &source[usize::from(field.range.start())..usize::from(field.range.end())],
                    )
                }
            {
                let property_name = field.name.as_deref().unwrap_or_default();
                out.push(Diagnostic::new(
                    DiagnosticCode::ArkUiPropertyTypeNoAny,
                    Severity::Error,
                    field.name_range,
                    format!(
                        "The type of the '@State' decorated attribute '{property_name}' cannot be any. Assign an explicit type."
                    ),
                ));
            }
        }
    }
    out
}

fn state_property_is_any(
    semantics: &Semantics<'_, '_>,
    members: &Members,
    name: Option<&str>,
    field_text: &str,
) -> bool {
    let Some(name) = name else {
        return false;
    };
    let Some(set) = members.set() else {
        return false;
    };
    match set.lookup(name) {
        MemberLookup::One(member) => match semantics.type_of(member) {
            MemberType::Known { display, .. } => display.trim() == "any",
            MemberType::Unknown(_) => implicit_any_without_initializer(field_text),
        },
        MemberLookup::Absent(_) => false,
    }
}

fn implicit_any_without_initializer(field_text: &str) -> bool {
    !field_text.contains('=') && !field_text.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_any_requires_no_annotation_or_initializer() {
        assert!(implicit_any_without_initializer("value"));
        assert!(!implicit_any_without_initializer("value = 1"));
        assert!(!implicit_any_without_initializer("value: any"));
    }
}
