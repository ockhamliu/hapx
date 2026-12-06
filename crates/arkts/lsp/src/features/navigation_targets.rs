//! Protocol projection for the shared semantic navigation targets.
//!
//! The three methods `textDocument/declaration`, `textDocument/typeDefinition`
//! and `textDocument/implementation` answer with `LocationLink`s, because the
//! client needs both the target's full declaration span and its name token,
//! plus the use-site origin the navigation family already proved. The family
//! itself stays protocol-free; this module is the only place those coordinates
//! become `lsp_types`.
//!
//! Every answer is the analysis query's: an empty target set is the protocol
//! `null`, and no branch invents a fallback location. A request that names no
//! declaration, whose type is unknown, or whose implementation cannot be
//! proven answers nothing.

use crate::analysis::navigation::NavigationTargetKind;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::lsp_projection::to_lsp_range;
use crate::features::request::RequestContext;
use lsp_types::{GotoDefinitionParams, GotoDefinitionResponse, LocationLink};

/// A semantic-navigation answer the snapshot cannot prove complete.
///
/// The handler maps this to the protocol's `RequestFailed`; a silently short
/// or empty `LocationLink` set would be a false success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationUnavailable {
    pub message: String,
}

/// The protocol answer to one `textDocument/declaration` request.
pub(crate) fn document_declaration(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Option<GotoDefinitionResponse> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let context = RequestContext::new(snapshot);
    answer(context.navigation().navigation_targets(
        NavigationTargetKind::Declaration,
        uri,
        position,
    ))
}

/// The protocol answer to one `textDocument/typeDefinition` request.
pub(crate) fn document_type_definition(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Option<GotoDefinitionResponse> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let context = RequestContext::new(snapshot);
    answer(context.navigation().navigation_targets(
        NavigationTargetKind::TypeDefinition,
        uri,
        position,
    ))
}

/// The protocol answer to one `textDocument/implementation` request.
pub(crate) fn document_implementation(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Result<Option<GotoDefinitionResponse>, NavigationUnavailable> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let context = RequestContext::new(snapshot);
    let outcome = context.navigation().navigation_targets(
        NavigationTargetKind::Implementation,
        uri,
        position,
    );
    match outcome.unavailable {
        Some(message) => Err(NavigationUnavailable { message }),
        None => Ok(answer(outcome)),
    }
}

/// Project one target answer, or the protocol's `null` for an empty set.
fn answer(answer: crate::features::navigation::TargetAnswer) -> Option<GotoDefinitionResponse> {
    let origin = answer
        .origin
        .as_ref()
        .map(|(module, range)| to_lsp_range(&module.document, *range));
    let links = answer
        .targets
        .iter()
        .map(|target| LocationLink {
            origin_selection_range: origin,
            target_uri: target.module.uri.parse().expect("snapshot URIs are valid"),
            target_range: to_lsp_range(&target.module.document, target.range),
            target_selection_range: to_lsp_range(&target.module.document, target.selection),
        })
        .collect::<Vec<_>>();
    match links.is_empty() {
        true => None,
        false => Some(GotoDefinitionResponse::Link(links)),
    }
}
