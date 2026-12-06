//! Call hierarchy (`textDocument/prepareCallHierarchy` and the two
//! `callHierarchy/*Calls` requests).
//!
//! A call hierarchy is a graph over **callables**, so the one fact every answer
//! keys on is a stable callable identity: the callable's declaring file and its
//! declaration-group identity token, plus the callable kind
//! (function/method/constructor/callable value). That is the same identity the
//! navigation core already hands back for an anchor
//! ([`Navigation::anchor_declaration_identity`]) and the same group token
//! `definition`/`references`/`rename` use
//! ([`canonical_identity`](crate::analysis::scope::canonical_identity)), so a
//! rename, a second request or a different overload of one group names the same
//! callable.
//!
//! # Where the answers come from
//!
//! * `prepareCallHierarchy` asks the navigation core for the declaration under
//!   the caret and converts it to a callable (a class name becomes its
//!   constructor group; a declarator whose initializer is an arrow/function
//!   expression becomes a callable value). It never guesses a callable from a
//!   name.
//! * `incomingCalls` starts from the declaration's **occurrence set**
//!   ([`Navigation::identity_occurrences`]) — the existing declaration/
//!   occurrence index, which already resolves `this.m`, imported members,
//!   closed files and SDK declarations — and keeps only the tokens that are
//!   syntactically a call (or, for an accessor, a proved read/write) of that
//!   identity. A token whose shape cannot be proved is not an edge. A
//!   constructor has no name of its own at its call sites, so its incoming set
//!   is the owning class's `new` call sites plus subclass `super(...)` calls.
//! * `outgoingCalls` tokenizes the callable's own body and resolves each call
//!   callee through the same navigation anchor. A callee the model cannot place
//!   is not an edge.
//!
//! No branch scans the project for text of its own and no branch re-resolves a
//! member or an import: both directions are projections of the queries above.
//!
//! # Fail-closed
//!
//! Incoming calls are only answerable when the project input table is complete
//! (otherwise a caller may live in a file the table does not hold) and the
//! result stays inside [`MAX_CALL_SITES`] (a budget overrun is an explicit
//! failure, never a truncated list). A cancelled snapshot, an item from another
//! model revision, and an item whose identity no longer names the same callable
//! all answer [`CallableUnavailable`], which the dispatcher maps to
//! `RequestFailed`. Outgoing calls need only the item's own file and fail closed
//! when its parse is unavailable.
//!
//! # One protocol edge
//!
//! This module is the call-hierarchy adapter edge: it builds `lsp_types` items
//! and reads the versioned `data` envelope the client echoes back. The semantic
//! coordinates stay the navigation core's.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    SymbolKind,
};
use serde::{Deserialize, Serialize};

use crate::analysis::module_graph::LoadedModule;
use crate::analysis::navigation::DeclId;
use crate::analysis::query::ParsedFile;
use crate::analysis::scope::canonical_identity;
use crate::analysis::sdk_surface::{SdkSurface, SurfaceDecl, SurfaceType};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::lsp_projection::{to_lsp_position, to_lsp_range};
use crate::features::navigation::tokens::{
    call_callee_end, identifier_chain, matching_group_end, matching_group_start, token_index_at,
    token_text,
};
use crate::features::navigation::{Anchor, Navigation, Occurrence, Role};
use crate::features::request::RequestContext;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange, path_to_uri};

/// The `data` envelope's schema version. A client echoing an older envelope is
/// refused rather than interpreted.
const DATA_VERSION: u32 = 2;

/// The most call sites one incoming/outgoing answer may hold. Exceeding it is a
/// coverage gap, so the request fails instead of returning a truncated graph.
const MAX_CALL_SITES: usize = 4_096;

/// The largest caller/target group count one answer may hold.
const MAX_GROUPS: usize = 1_024;

/// A call hierarchy answer the snapshot cannot prove complete.
///
/// The dispatcher maps this to `RequestFailed`; a short or empty list would be a
/// false success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallableUnavailable {
    pub message: String,
}

impl CallableUnavailable {
    fn new(message: impl Into<String>) -> CallableUnavailable {
        CallableUnavailable {
            message: message.into(),
        }
    }
}

/// What kind of declaration a callable is, as the hierarchy item reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CallableKind {
    Function,
    Method,
    Constructor,
    Callable,
}

impl CallableKind {
    const fn as_str(self) -> &'static str {
        match self {
            CallableKind::Function => "function",
            CallableKind::Method => "method",
            CallableKind::Constructor => "constructor",
            CallableKind::Callable => "callable",
        }
    }

    fn from_str(text: &str) -> Option<CallableKind> {
        Some(match text {
            "function" => CallableKind::Function,
            "method" => CallableKind::Method,
            "constructor" => CallableKind::Constructor,
            "callable" => CallableKind::Callable,
            _ => return None,
        })
    }

    const fn lsp_kind(self) -> SymbolKind {
        match self {
            CallableKind::Constructor => SymbolKind::CONSTRUCTOR,
            CallableKind::Method => SymbolKind::METHOD,
            CallableKind::Function | CallableKind::Callable => SymbolKind::FUNCTION,
        }
    }
}

/// The accessor half of a `get`/`set` pair.
///
/// The binder merges an accessor pair into one declaration-group identity, but
/// a getter and a setter are two callables with two bodies; the kind is carried
/// beside the identity so the pair never collapses in the hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Accessor {
    Get,
    Set,
}

impl Accessor {
    const fn as_str(self) -> &'static str {
        match self {
            Accessor::Get => "get",
            Accessor::Set => "set",
        }
    }

    fn from_str(text: &str) -> Option<Accessor> {
        Some(match text {
            "get" => Accessor::Get,
            "set" => Accessor::Set,
            _ => return None,
        })
    }
}

/// The stable identity of one callable: its file, its declaration-group token,
/// its kind and (for an accessor) the get/set half.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallableId {
    path: PathBuf,
    identity: TextRange,
    kind: CallableKind,
    accessor: Option<Accessor>,
}

/// One callable resolved in the current snapshot.
#[derive(Debug, Clone)]
struct Callable {
    module: Arc<LoadedModule>,
    id: CallableId,
    name: String,
    range: TextRange,
    selection: TextRange,
    detail: Option<String>,
    /// The brace/expression body whose calls are this callable's outgoing set.
    body: Option<TextRange>,
    /// The owning type body's name token, for a method or constructor.
    owner: Option<(PathBuf, TextRange)>,
    /// The get/set half when the callable is an accessor.
    accessor: Option<Accessor>,
}

impl Callable {
    fn uri(&self) -> lsp_types::Uri {
        path_to_uri(&self.module.path)
            .parse()
            .expect("snapshot paths encode to valid URIs")
    }
}

/// The `data` envelope a client echoes back from a hierarchy item.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CallableData {
    v: u32,
    path: String,
    start: u32,
    end: u32,
    kind: String,
    #[serde(default)]
    accessor: Option<String>,
    #[serde(default)]
    accessor_start: Option<u32>,
    #[serde(default)]
    accessor_end: Option<u32>,
    snapshot: u64,
    load: u8,
    structural: u64,
    inputs: u64,
}

/// `textDocument/prepareCallHierarchy`'s answer.
pub(crate) fn prepare_call_hierarchy(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyPrepareParams,
) -> Option<Vec<CallHierarchyItem>> {
    if snapshot.cancelled() {
        return None;
    }
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let context = RequestContext::new(snapshot);
    let navigation = context.navigation();
    let anchor = navigation.anchor(uri, position)?;
    let callable = callable_from_anchor(snapshot, &context, navigation, &anchor)?;
    Some(vec![protocol_item(&callable, snapshot)])
}

/// `callHierarchy/incomingCalls`'s answer.
pub(crate) fn incoming_calls(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyIncomingCallsParams,
) -> Result<Option<Vec<CallHierarchyIncomingCall>>, CallableUnavailable> {
    if snapshot.cancelled() {
        return Err(CallableUnavailable::new(
            "call hierarchy request was cancelled",
        ));
    }
    let mut item = params.item.clone();
    let target = resolve_item(snapshot, &mut item)?;
    // A reverse answer is only complete over the whole project: a caller in a
    // file the table does not hold would be silently missing.
    if !snapshot.project_inputs_complete() {
        return Err(CallableUnavailable::new(
            "incoming call hierarchy needs the complete project input table",
        ));
    }
    let context = RequestContext::new(snapshot);
    let semantics = context.semantics();
    let surface = semantics.surface();
    let mut sites = declaration_call_sites(snapshot, &context, &surface, &target);
    sites.extend(super_call_sites(
        snapshot, &context, &semantics, &surface, &target,
    )?);
    sites.sort_by_key(|site| site.order());
    sites.dedup_by(|a, b| a.same_site(b));
    if sites.len() > MAX_CALL_SITES {
        return Err(CallableUnavailable::new(format!(
            "call hierarchy budget exhausted: {} call sites exceed the {MAX_CALL_SITES} cap",
            sites.len()
        )));
    }
    let mut groups: BTreeMap<Vec<u8>, (Callable, Vec<TextRange>)> = BTreeMap::new();
    for site in sites {
        let entry = groups
            .entry(site.caller.id.key())
            .or_insert_with(|| (site.caller.clone(), Vec::new()));
        entry.1.push(site.range);
    }
    if groups.len() > MAX_GROUPS {
        return Err(CallableUnavailable::new(format!(
            "call hierarchy budget exhausted: {} callers exceed the {MAX_GROUPS} cap",
            groups.len()
        )));
    }
    if groups.is_empty() {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(
        groups
            .into_values()
            .map(|(caller, ranges)| CallHierarchyIncomingCall {
                from: protocol_item(&caller, snapshot),
                from_ranges: ranges
                    .into_iter()
                    .map(|range| to_lsp_range(&caller.module.document, range))
                    .collect(),
            })
            .collect(),
    ))
}

/// `callHierarchy/outgoingCalls`'s answer.
pub(crate) fn outgoing_calls(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyOutgoingCallsParams,
) -> Result<Option<Vec<CallHierarchyOutgoingCall>>, CallableUnavailable> {
    if snapshot.cancelled() {
        return Err(CallableUnavailable::new(
            "call hierarchy request was cancelled",
        ));
    }
    let mut item = params.item.clone();
    let caller = resolve_item(snapshot, &mut item)?;
    let Some(body) = caller.body else {
        return Ok(Some(Vec::new()));
    };
    let context = RequestContext::new(snapshot);
    let semantics = context.semantics();
    let surface = semantics.surface();
    let sites = outgoing_sites(snapshot, &context, &surface, &caller, body);
    if sites.len() > MAX_CALL_SITES {
        return Err(CallableUnavailable::new(format!(
            "call hierarchy budget exhausted: {} call sites exceed the {MAX_CALL_SITES} cap",
            sites.len()
        )));
    }
    let mut groups: BTreeMap<Vec<u8>, (Callable, Vec<TextRange>)> = BTreeMap::new();
    for site in sites {
        let entry = groups
            .entry(site.target.id.key())
            .or_insert_with(|| (site.target.clone(), Vec::new()));
        entry.1.push(site.range);
    }
    if groups.len() > MAX_GROUPS {
        return Err(CallableUnavailable::new(format!(
            "call hierarchy budget exhausted: {} callees exceed the {MAX_GROUPS} cap",
            groups.len()
        )));
    }
    if groups.is_empty() {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(
        groups
            .into_values()
            .map(|(target, ranges)| CallHierarchyOutgoingCall {
                to: protocol_item(&target, snapshot),
                from_ranges: ranges
                    .into_iter()
                    .map(|range| to_lsp_range(&caller.module.document, range))
                    .collect(),
            })
            .collect(),
    ))
}

impl CallableId {
    fn key(&self) -> Vec<u8> {
        let mut key = Vec::new();
        key.extend_from_slice(self.path.as_os_str().as_encoded_bytes());
        key.push(0);
        key.extend_from_slice(&u32::from(self.identity.start()).to_le_bytes());
        key.extend_from_slice(&u32::from(self.identity.end()).to_le_bytes());
        key.push(0);
        key.push(self.kind.as_str().len() as u8);
        key.extend_from_slice(self.kind.as_str().as_bytes());
        key.push(match self.accessor {
            None => 0,
            Some(Accessor::Get) => 1,
            Some(Accessor::Set) => 2,
        });
        key
    }
}

/// One proved call site and the callable it would appear under.
struct Site {
    caller: Callable,
    target: Callable,
    module: Arc<LoadedModule>,
    range: TextRange,
}

impl Site {
    fn order(&self) -> (PathBuf, u32, u32) {
        (
            self.module.path.clone(),
            self.range.start().into(),
            self.range.end().into(),
        )
    }

    fn same_site(&self, other: &Site) -> bool {
        self.module.path == other.module.path
            && self.range == other.range
            && self.caller.id == other.caller.id
            && self.target.id == other.target.id
    }
}

// ---------------------------------------------------------------- prepare ---

/// The callable the anchored declaration names, when the anchor names one.
fn callable_from_anchor(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    navigation: &Navigation<'_>,
    anchor: &Anchor,
) -> Option<Callable> {
    let semantics = context.semantics();
    let surface = semantics.surface();
    callable_from_anchor_in(snapshot, navigation, anchor, &surface)
}

fn callable_from_anchor_in(
    snapshot: &AnalysisSnapshot,
    navigation: &Navigation<'_>,
    anchor: &Anchor,
    surface: &SdkSurface<'_, '_>,
) -> Option<Callable> {
    let (path, name_range) = navigation.anchor_declaration_identity(anchor)?;
    let module = match path == anchor.file.path {
        true => Arc::clone(&anchor.file),
        false => navigation.graph().load(&path)?,
    };
    let parsed = parsed_module(snapshot, &module)?;
    let items = &parsed.output.module.items;
    // The anchor's identity is the declaration *group*, and an accessor pair
    // shares one. A declaration token names its own half directly; a use site
    // does not, so the read/write context under the caret selects the half of
    // the owning class's accessor pair. When the selected half does not exist
    // (a write to a getter-only property), the answer is empty rather than the
    // other half.
    let caret_range = (path == anchor.file.path).then_some(anchor.identifier.range);
    let caret_declaration = caret_range.and_then(|range| surface.declaration_at(&module, range));
    let declaration = match caret_declaration {
        Some(declaration) => declaration,
        None => {
            let base = surface.declaration_at(&module, name_range)?;
            let pair = accessor_pair_items(items, &base);
            if pair.is_empty() {
                base
            } else {
                let tokens = navigation.token_run(&anchor.file);
                let index = token_index_at(&tokens, anchor.identifier.range.start())?;
                let wanted = if write_context(&tokens, index) {
                    Accessor::Set
                } else {
                    Accessor::Get
                };
                let item = pair
                    .into_iter()
                    .find(|item| item_accessor(item) == Some(wanted))?;
                surface.declaration_at(&module, item.name_range?)?
            }
        }
    };
    callable_of_declaration(surface, &module, items, &declaration)
}

/// The `get`/`set` members of the same owning class and name as `base`, when
/// `base` is one of an accessor pair. The pair is looked up by class identity
/// and name, because the binder may give each accessor its own group identity.
fn accessor_pair_items<'a>(items: &'a [Item], base: &SurfaceDecl) -> Vec<&'a Item> {
    let (Some(parent), Some(name)) = (base.parent_name_range, base.name.as_deref()) else {
        return Vec::new();
    };
    walk_items(items)
        .into_iter()
        .filter(|hit| {
            hit.item.kind == ItemKind::Function
                && hit.item.name.as_deref() == Some(name)
                && hit
                    .parent
                    .is_some_and(|owner| owner.name_range == Some(parent))
                && item_accessor(hit.item).is_some()
        })
        .map(|hit| hit.item)
        .collect()
}

/// The callable a declaration denotes.
///
/// A class/struct declaration is the constructor callable its `new` sites name;
/// a function/method/constructor keeps its own declaration group; a value
/// declarator is a callable only when its initializer is an arrow or function
/// expression this file's outline records.
fn callable_of_declaration(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    items: &[Item],
    declaration: &SurfaceDecl,
) -> Option<Callable> {
    match declaration.kind {
        ItemKind::Class | ItemKind::Struct => {
            constructor_callable(surface, module, items, declaration)
        }
        ItemKind::Function => function_callable(surface, module, items, declaration),
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field => {
            callable_value(module, items, declaration)
        }
        _ => None,
    }
}

fn function_callable(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    items: &[Item],
    declaration: &SurfaceDecl,
) -> Option<Callable> {
    // A constructor's stable identity is its class's constructor group, so an
    // overload signature and the implementation answer the same callable and
    // share the implementation body.
    if declaration.name.as_deref() == Some("constructor")
        && let Some(owner_range) = declaration.parent_name_range
    {
        let owner = surface.declaration_at(module, owner_range)?;
        return constructor_callable(surface, module, items, &owner);
    }
    let walk = walk_items(items);
    let identity = canonical_identity(&module.scope, declaration.name_range);
    let kind = if declaration.name.as_deref() == Some("constructor") {
        CallableKind::Constructor
    } else if declaration.parent_name_range.is_some() {
        CallableKind::Method
    } else {
        CallableKind::Function
    };
    let hit = walk.iter().find(|hit| {
        hit.item.kind == ItemKind::Function
            && hit.item.name_range == Some(declaration.name_range)
            && hit
                .item
                .name_range
                .is_some_and(|range| canonical_identity(&module.scope, range) == identity)
    })?;
    let accessor = item_accessor(hit.item);
    // An accessor pair shares the binder's group identity but not a body: the
    // getter's body must never stand in for the setter's. Only a plain
    // function/method overload group borrows the implementation's body.
    let body = match accessor {
        Some(_) => hit.item.body_range.or(declaration.body_range),
        None => {
            walk.iter()
                .filter(|other| {
                    other.item.kind == ItemKind::Function
                        && other.item.name_range.is_some_and(|range| {
                            canonical_identity(&module.scope, range) == identity
                        })
                })
                .find_map(|other| other.item.body_range)
                .or(declaration.body_range)
        }
    };
    let owner = declaration
        .parent_name_range
        .map(|range| (module.path.clone(), range));
    Some(Callable {
        module: Arc::clone(module),
        id: CallableId {
            path: module.path.clone(),
            identity,
            kind,
            accessor,
        },
        name: declaration
            .name
            .clone()
            .unwrap_or_else(|| "constructor".to_string()),
        range: hit.item.range,
        selection: declaration.name_range,
        detail: Some(declaration.headline.clone()),
        body,
        owner,
        accessor,
    })
}

/// The constructor group of a class/struct, or the class itself when it
/// declares no constructor (no implicit constructor is invented).
fn constructor_callable(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    items: &[Item],
    declaration: &SurfaceDecl,
) -> Option<Callable> {
    let class_identity = canonical_identity(&module.scope, declaration.name_range);
    let walk = walk_items(items);
    let mut group: Vec<&Item> = walk
        .iter()
        .filter(|hit| {
            hit.item.kind == ItemKind::Function
                && hit.item.name.as_deref() == Some("constructor")
                && hit
                    .parent
                    .is_some_and(|parent| parent.name_range == Some(declaration.name_range))
        })
        .map(|hit| hit.item)
        .collect();
    if group.is_empty() {
        return implicit_constructor(module, declaration, class_identity);
    }
    group.sort_by_key(|item| item.name_range.map(|range| range.start()));
    let leader = group
        .iter()
        .find(|item| item.body_range.is_some())
        .copied()
        .or_else(|| group.first().copied())?;
    let member_range = leader.name_range?;
    let identity = canonical_identity(&module.scope, member_range);
    let member = surface.declaration_at(module, member_range)?;
    let body = group
        .iter()
        .find_map(|item| item.body_range)
        .or(member.body_range);
    Some(Callable {
        module: Arc::clone(module),
        id: CallableId {
            path: module.path.clone(),
            identity,
            kind: CallableKind::Constructor,
            accessor: None,
        },
        name: declaration
            .name
            .clone()
            .unwrap_or_else(|| "constructor".to_string()),
        range: leader.range,
        selection: member_range,
        detail: Some(member.headline),
        body,
        owner: Some((module.path.clone(), declaration.name_range)),
        accessor: None,
    })
}

fn implicit_constructor(
    module: &Arc<LoadedModule>,
    declaration: &SurfaceDecl,
    identity: TextRange,
) -> Option<Callable> {
    Some(Callable {
        module: Arc::clone(module),
        id: CallableId {
            path: module.path.clone(),
            identity,
            kind: CallableKind::Constructor,
            accessor: None,
        },
        name: declaration.name.clone().unwrap_or_default(),
        range: declaration.range,
        selection: declaration.name_range,
        detail: Some(declaration.headline.clone()),
        body: None,
        owner: Some((module.path.clone(), declaration.name_range)),
        accessor: None,
    })
}

fn callable_value(
    module: &Arc<LoadedModule>,
    items: &[Item],
    declaration: &SurfaceDecl,
) -> Option<Callable> {
    let walk = walk_items(items);
    let identity = canonical_identity(&module.scope, declaration.name_range);
    // The parser records the declaration statement and its first declarator with
    // the same name token; only the declarator owns the initializer the
    // expression body is attached beside.
    let (hit, body) = walk
        .iter()
        .filter(|hit| {
            hit.item.name_range == Some(declaration.name_range)
                && matches!(
                    hit.item.kind,
                    ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
                )
        })
        .find_map(|hit| callable_initializer(hit, &walk).map(|(body, _)| (hit, body)))?;
    Some(Callable {
        module: Arc::clone(module),
        id: CallableId {
            path: module.path.clone(),
            identity,
            kind: CallableKind::Callable,
            accessor: None,
        },
        name: declaration.name.clone()?,
        range: hit.item.range,
        selection: declaration.name_range,
        detail: Some(declaration.headline.clone()),
        body,
        owner: None,
        accessor: None,
    })
}

/// The get/set keyword an accessor member records, if it is one.
fn item_accessor(item: &Item) -> Option<Accessor> {
    let accessor = item.signature.as_ref()?.accessor?;
    Some(match accessor {
        crate::syntax::ast::AccessorKind::Get => Accessor::Get,
        crate::syntax::ast::AccessorKind::Set => Accessor::Set,
    })
}

/// The arrow/function-expression initializer attached beside `declarator`, as
/// its body span and full expression span.
///
/// The parser attaches a callable initializer to the enclosing declaration as a
/// sibling of the declarator (the declarator keeps only object literals), so the
/// question is asked of the parent's member list with the declarator's own span
/// as the proof the body is *its* value.
fn callable_initializer(
    declarator: &ItemRef<'_>,
    walk: &[ItemRef<'_>],
) -> Option<(Option<TextRange>, TextRange)> {
    let parent = declarator.parent?;
    walk.iter()
        .find(|hit| {
            hit.parent.is_some_and(|owner| std::ptr::eq(owner, parent))
                && matches!(hit.item.kind, ItemKind::ArrowFunction | ItemKind::Function)
                && declarator.item.range.contains(hit.item.range.start())
                && hit.item.range.end() <= declarator.item.range.end()
        })
        .map(|hit| (hit.item.body_range, hit.item.range))
}

// ------------------------------------------------------------- resolve item ---

/// The client-controlled `data` envelope's node cap. The envelope is a flat
/// record; anything deeper or wider is not this server's item.
const MAX_ENVELOPE_NODES: usize = 256;

/// Whether `value` holds at most [`MAX_ENVELOPE_NODES`] nodes (iterative, so a
/// deeply nested hostile value cannot recurse).
fn envelope_within_bound(value: &serde_json::Value) -> bool {
    let mut stack = vec![value];
    let mut nodes = 0usize;
    while let Some(value) = stack.pop() {
        nodes += 1;
        if nodes > MAX_ENVELOPE_NODES {
            return false;
        }
        match value {
            serde_json::Value::Array(items) => stack.extend(items),
            serde_json::Value::Object(fields) => stack.extend(fields.values()),
            _ => {}
        }
    }
    true
}

/// Resolve a client-echoed hierarchy item back to the callable it names in the
/// current snapshot, refusing a stale envelope or an identity that no longer
/// denotes the same callable.
fn resolve_item(
    snapshot: &AnalysisSnapshot,
    item: &mut CallHierarchyItem,
) -> Result<Callable, CallableUnavailable> {
    let data = item
        .data
        .take()
        .ok_or_else(|| CallableUnavailable::new("call hierarchy item carries no data envelope"))?;
    // The client controls this value: bound its shape before deserializing so
    // an oversized envelope is refused instead of walked.
    if !envelope_within_bound(&data) {
        return Err(CallableUnavailable::new(
            "call hierarchy item data envelope is too large",
        ));
    }
    let envelope: CallableData = serde_json::from_value(data)
        .map_err(|_| CallableUnavailable::new("call hierarchy item data envelope is malformed"))?;
    if envelope.v != DATA_VERSION {
        return Err(CallableUnavailable::new(format!(
            "call hierarchy item data version {} is unsupported (expected {DATA_VERSION})",
            envelope.v
        )));
    }
    let kind = CallableKind::from_str(&envelope.kind)
        .ok_or_else(|| CallableUnavailable::new("call hierarchy item data kind is unknown"))?;
    let version = snapshot.model_version();
    if envelope.snapshot != version.snapshot
        || envelope.load != load_state_code(version.load)
        || envelope.structural != version.structural
        || envelope.inputs != version.inputs
    {
        return Err(CallableUnavailable::new(
            "call hierarchy item is stale; run prepareCallHierarchy again",
        ));
    }
    let path = PathBuf::from(&envelope.path);
    let identity = TextRange::new(envelope.start.into(), envelope.end.into());
    let accessor = envelope
        .accessor
        .as_deref()
        .map(|text| {
            Accessor::from_str(text)
                .ok_or_else(|| CallableUnavailable::new("call hierarchy item accessor is unknown"))
        })
        .transpose()?;
    let accessor_range = match (accessor, envelope.accessor_start, envelope.accessor_end) {
        (Some(_), Some(start), Some(end)) => Some(TextRange::new(start.into(), end.into())),
        (None, None, None) => None,
        _ => {
            return Err(CallableUnavailable::new(
                "call hierarchy item accessor envelope is incomplete",
            ));
        }
    };
    resolve_callable(snapshot, &path, identity, kind, accessor, accessor_range).ok_or_else(|| {
        CallableUnavailable::new(
            "call hierarchy item no longer names the same callable in this snapshot",
        )
    })
}

fn resolve_callable(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    identity: TextRange,
    kind: CallableKind,
    accessor: Option<Accessor>,
    accessor_range: Option<TextRange>,
) -> Option<Callable> {
    let context = RequestContext::new(snapshot);
    let navigation = context.navigation();
    let module = navigation.graph().load(path)?;
    let parsed = parsed_module(snapshot, &module)?;
    let items = &parsed.output.module.items;
    let walk = walk_items(items);
    let semantics = context.semantics();
    let surface = semantics.surface();
    for hit in &walk {
        let Some(name_range) = hit.item.name_range else {
            continue;
        };
        if canonical_identity(&module.scope, name_range) != identity {
            continue;
        }
        // An accessor pair shares the group identity; the get/set half and its
        // own name token are what select one callable out of the pair.
        if let Some(accessor) = accessor
            && (Some(name_range) != accessor_range || item_accessor(hit.item) != Some(accessor))
        {
            continue;
        }
        let Some(declaration) = surface.declaration_at(&module, name_range) else {
            continue;
        };
        let Some(callable) = callable_of_declaration(&surface, &module, items, &declaration) else {
            continue;
        };
        if callable.id.identity == identity
            && callable.id.kind == kind
            && callable.id.accessor == accessor
        {
            return Some(callable);
        }
    }
    None
}

// -------------------------------------------------------------- incoming ---

fn declaration_call_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    target: &Callable,
) -> Vec<Site> {
    let (path, name_range) = match target.id.kind {
        // A constructor's call sites spell the **class**, not the constructor
        // keyword; the class occurrence set is the only reverse index that holds
        // them.
        CallableKind::Constructor => target
            .owner
            .clone()
            .unwrap_or_else(|| (target.id.path.clone(), target.id.identity)),
        _ => (target.id.path.clone(), target.id.identity),
    };
    let navigation = context.navigation();
    let occurrences = navigation.identity_occurrences(&path, name_range);
    let mut sites = Vec::new();
    for occurrence in occurrences {
        if occurrence.role == Role::Declaration {
            continue;
        }
        if let Some(site) = site_of_occurrence(snapshot, context, surface, target, &occurrence) {
            sites.push(site);
        }
    }
    sites
}

fn site_of_occurrence(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    target: &Callable,
    occurrence: &Occurrence,
) -> Option<Site> {
    let navigation = context.navigation();
    let module = navigation.graph().load_uri(&occurrence.uri)?;
    let tokens = navigation.token_run(&module);
    let index = token_index_at(&tokens, occurrence.range.start())?;
    // A string-key member (`box['value']`) records the content's range; the
    // token is the quoted string around it.
    let string_key = tokens[index].kind == TokenKind::String
        && tokens[index].range.contains(occurrence.range.start());
    if tokens[index].range != occurrence.range && !string_key {
        return None;
    }
    let is_call = match (target.accessor, target.id.kind) {
        // A property access is the accessor's call site: a write proves the
        // setter, every non-write spelling proves the getter.
        (Some(Accessor::Get), _) => !write_context(&tokens, index),
        (Some(Accessor::Set), _) => write_context(&tokens, index),
        (None, CallableKind::Constructor) => {
            construct_call_at(module.document.text(), &tokens, index)
        }
        (None, _) => call_paren_after(&tokens, index).is_some(),
    };
    if !is_call {
        return None;
    }
    // A call's worker can only be expressed as a hierarchy item when it is
    // itself a callable; a module-level initializer has no caller item.
    let caller = enclosing_callable(snapshot, surface, &module, occurrence.range.start())?;
    Some(Site {
        caller,
        target: target.clone(),
        module,
        range: occurrence.range,
    })
}

/// The `super` call sites an inheriting class spells: `super.m(...)` for a
/// method, `super.accessor` for a getter/setter read or write, and `super(...)`
/// for a constructor.
///
/// `super` is not an occurrence of the member — the occurrence scan reads
/// receiver spellings, and `super` is not one — so the edge is proved from the
/// shared heritage facts instead. The nearest ancestor that declares the
/// member is the one `super` reaches; an intermediate override stops the walk,
/// so a deep subclass's `super.m` never lands on the grandparent by accident.
fn super_call_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    surface: &SdkSurface<'_, '_>,
    target: &Callable,
) -> Result<Vec<Site>, CallableUnavailable> {
    match target.id.kind {
        CallableKind::Method => method_super_sites(snapshot, context, semantics, surface, target),
        CallableKind::Constructor => {
            constructor_super_sites(snapshot, context, semantics, surface, target)
        }
        CallableKind::Function | CallableKind::Callable => Ok(Vec::new()),
    }
}

fn method_super_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    surface: &SdkSurface<'_, '_>,
    target: &Callable,
) -> Result<Vec<Site>, CallableUnavailable> {
    let Some((owner_path, owner_range)) = target.owner.clone() else {
        return Ok(Vec::new());
    };
    let Some(owner_module) = context.navigation().graph().load(&owner_path) else {
        return Ok(Vec::new());
    };
    let Some(owner) = surface.declaration_at(&owner_module, owner_range) else {
        return Ok(Vec::new());
    };
    let index = snapshot.implementation_index(semantics);
    if !index.is_complete() {
        return Err(CallableUnavailable::new(
            index
                .incomplete_reason()
                .unwrap_or_else(|| "call hierarchy heritage index is incomplete".to_string()),
        ));
    }
    let owner_id = DeclId {
        path: owner.module.path.clone(),
        name_range: owner.name_range,
    };
    let mut sites = Vec::new();
    for subtype in index.subtypes(&owner_id) {
        let Some((base, member)) = nearest_super_member(surface, subtype, &target.name) else {
            continue;
        };
        if declaration_owner(&member).as_ref() != Some(&owner_id)
            || base.module.path != owner_id.path
        {
            continue;
        }
        if !super_member_matches(snapshot, surface, &base, &member, target.accessor) {
            continue;
        }
        let Some(parsed) = parsed_module(snapshot, &subtype.module) else {
            continue;
        };
        let walk = walk_items(&parsed.output.module.items);
        let Some(class) = walk.iter().find(|hit| {
            hit.item.name_range == Some(subtype.name_range)
                && matches!(hit.item.kind, ItemKind::Class | ItemKind::Struct)
        }) else {
            continue;
        };
        let class_body = class.item.body_range.unwrap_or(class.item.range);
        let tokens = context.navigation().token_run(&subtype.module);
        let text = subtype.module.document.text();
        for index in 0..tokens.len() {
            if tokens[index].kind != TokenKind::Ident
                || !class_body.contains(tokens[index].range.start())
                || token_text(text, tokens[index].range) != "super"
            {
                continue;
            }
            let Some(dot) = tokens.get(index + 1) else {
                continue;
            };
            let Some(member) = tokens.get(index + 2) else {
                continue;
            };
            if !matches!(dot.kind, TokenKind::Dot | TokenKind::QuestionDot)
                || member.kind != TokenKind::Ident
                || token_text(text, member.range) != target.name
            {
                continue;
            }
            match target.accessor {
                Some(Accessor::Get) if write_context(&tokens, index + 2) => continue,
                Some(Accessor::Set) if !write_context(&tokens, index + 2) => continue,
                Some(_) => {}
                None => {
                    let Some(paren) = call_paren_after(&tokens, index + 2) else {
                        continue;
                    };
                    if !class_body.contains(tokens[paren].range.start()) {
                        continue;
                    }
                }
            }
            // A nested class inside this body has its own `super`; only the
            // subtype's own class body proves an edge to `owner`.
            if innermost_class(&walk, member.range.start()).and_then(|hit| hit.item.name_range)
                != Some(subtype.name_range)
            {
                continue;
            }
            let Some(caller) =
                enclosing_callable(snapshot, surface, &subtype.module, member.range.start())
            else {
                continue;
            };
            sites.push(Site {
                caller,
                target: target.clone(),
                module: Arc::clone(&subtype.module),
                range: member.range,
            });
        }
    }
    Ok(sites)
}

/// The `super(...)` call sites of a base constructor: every direct subclass's
/// constructor body. `super(...)` always names the direct base constructor, so
/// this half needs no member-lineage walk.
fn constructor_super_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    surface: &SdkSurface<'_, '_>,
    target: &Callable,
) -> Result<Vec<Site>, CallableUnavailable> {
    let Some((owner_path, owner_range)) = target.owner.clone() else {
        return Ok(Vec::new());
    };
    let Some(owner_module) = context.navigation().graph().load(&owner_path) else {
        return Ok(Vec::new());
    };
    let Some(owner) = surface.declaration_at(&owner_module, owner_range) else {
        return Ok(Vec::new());
    };
    let index = snapshot.implementation_index(semantics);
    if !index.is_complete() {
        return Err(CallableUnavailable::new(
            index
                .incomplete_reason()
                .unwrap_or_else(|| "call hierarchy heritage index is incomplete".to_string()),
        ));
    }
    let owner_id = DeclId {
        path: owner.module.path.clone(),
        name_range: owner.name_range,
    };
    let mut sites = Vec::new();
    for subtype in index.subtypes(&owner_id) {
        if !direct_base_is(surface, subtype, &owner_id) {
            continue;
        }
        let Some(parsed) = parsed_module(snapshot, &subtype.module) else {
            continue;
        };
        let walk = walk_items(&parsed.output.module.items);
        // A constructor overload group's signatures are bodyless; the
        // implementation is the group's body-bearing member.
        let Some(body) = walk
            .iter()
            .filter(|hit| {
                hit.item.kind == ItemKind::Function
                    && hit.item.name.as_deref() == Some("constructor")
                    && hit
                        .parent
                        .is_some_and(|parent| parent.name_range == Some(subtype.name_range))
            })
            .find_map(|hit| hit.item.body_range)
        else {
            continue;
        };
        let tokens = context.navigation().token_run(&subtype.module);
        let text = subtype.module.document.text();
        for index in 0..tokens.len() {
            if tokens[index].kind != TokenKind::Ident
                || !body.contains(tokens[index].range.start())
                || token_text(text, tokens[index].range) != "super"
            {
                continue;
            }
            if call_paren_after(&tokens, index).is_none() {
                continue;
            }
            let Some(caller) = enclosing_callable(
                snapshot,
                surface,
                &subtype.module,
                tokens[index].range.start(),
            ) else {
                continue;
            };
            sites.push(Site {
                caller,
                target: target.clone(),
                module: Arc::clone(&subtype.module),
                range: tokens[index].range,
            });
        }
    }
    Ok(sites)
}

/// The innermost class/struct item whose span contains `offset`.
fn innermost_class<'a>(walk: &'a [ItemRef<'a>], offset: TextPosition) -> Option<&'a ItemRef<'a>> {
    walk.iter()
        .filter(|hit| matches!(hit.item.kind, ItemKind::Class | ItemKind::Struct))
        .filter(|hit| {
            let body = hit.item.body_range.unwrap_or(hit.item.range);
            body.contains(offset)
        })
        .min_by_key(|hit| {
            let body = hit.item.body_range.unwrap_or(hit.item.range);
            body.end() - body.start()
        })
}

/// The nearest ancestor declaration of `name` a `super.name` from `subtype`
/// reaches, walking the single `extends` chain and stopping at the first own
/// member. A later override therefore shadows the grandparent, exactly as the
/// language resolves `super`.
fn nearest_super_member(
    surface: &SdkSurface<'_, '_>,
    subtype: &SurfaceDecl,
    name: &str,
) -> Option<(SurfaceDecl, SurfaceDecl)> {
    let mut current = subtype.clone();
    let mut seen = HashSet::new();
    for _ in 0..MAX_SUPER_DEPTH {
        let base = extends_base(surface, &current)?;
        let id = DeclId {
            path: base.module.path.clone(),
            name_range: base.name_range,
        };
        if !seen.insert(id) {
            return None;
        }
        if let Some(member) = surface
            .members_of(&base)
            .members
            .into_iter()
            .find(|member| !member.inherited && member.name == name)
        {
            return Some((base, member.declaration));
        }
        current = base;
    }
    None
}

/// Whether the ancestor's own declaration `member` is the shape `accessor`
/// names: a plain function for a method target, or the requested get/set half
/// of an accessor pair. A same-named field or accessor shadows the method and
/// is not an edge for it.
fn super_member_matches(
    snapshot: &AnalysisSnapshot,
    surface: &SdkSurface<'_, '_>,
    base: &SurfaceDecl,
    member: &SurfaceDecl,
    accessor: Option<Accessor>,
) -> bool {
    match accessor {
        None => {
            member.kind == ItemKind::Function && member_item_accessor(snapshot, member).is_none()
        }
        Some(wanted) => ancestor_accessor(
            snapshot,
            surface,
            base,
            &member.name.clone().unwrap_or_default(),
            wanted,
        )
        .is_some(),
    }
}

/// The requested accessor declaration of `name` owned by `base`.
fn ancestor_accessor(
    snapshot: &AnalysisSnapshot,
    surface: &SdkSurface<'_, '_>,
    base: &SurfaceDecl,
    name: &str,
    wanted: Accessor,
) -> Option<SurfaceDecl> {
    let parsed = parsed_module(snapshot, &base.module)?;
    let walk = walk_items(&parsed.output.module.items);
    let item = walk.iter().find(|hit| {
        hit.item.kind == ItemKind::Function
            && hit.item.name.as_deref() == Some(name)
            && hit
                .parent
                .is_some_and(|parent| parent.name_range == Some(base.name_range))
            && item_accessor(hit.item) == Some(wanted)
    })?;
    surface.declaration_at(&base.module, item.item.name_range?)
}

/// The get/set half an item records, looked up by its declaration identity.
fn member_item_accessor(snapshot: &AnalysisSnapshot, member: &SurfaceDecl) -> Option<Accessor> {
    let parsed = parsed_module(snapshot, &member.module)?;
    let walk = walk_items(&parsed.output.module.items);
    walk.iter()
        .find(|hit| hit.item.name_range == Some(member.name_range))
        .and_then(|hit| item_accessor(hit.item))
}

/// The first non-`implements` base declaration of `decl`.
fn extends_base(surface: &SdkSurface<'_, '_>, decl: &SurfaceDecl) -> Option<SurfaceDecl> {
    for heritage in surface.heritage_of(decl) {
        if heritage.implements {
            continue;
        }
        let SurfaceType::Name { path, .. } = &heritage.written else {
            continue;
        };
        let resolved = surface.resolve_group_in(&decl.module, &path.join("."));
        if let Some(base) = resolved
            .into_iter()
            .find(|base| matches!(base.kind, ItemKind::Class | ItemKind::Struct))
        {
            return Some(base);
        }
    }
    None
}

/// The class/struct identity that declares `member`.
fn declaration_owner(member: &SurfaceDecl) -> Option<DeclId> {
    member.parent_name_range.map(|name_range| DeclId {
        path: member.module.path.clone(),
        name_range,
    })
}

/// Whether `subtype` names `owner` in its **direct** `extends` clause.
fn direct_base_is(surface: &SdkSurface<'_, '_>, subtype: &SurfaceDecl, owner: &DeclId) -> bool {
    extends_base(surface, subtype)
        .is_some_and(|base| base.module.path == owner.path && base.name_range == owner.name_range)
}

const MAX_SUPER_DEPTH: usize = 64;

// -------------------------------------------------------------- outgoing ---

fn outgoing_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    caller: &Callable,
    body: TextRange,
) -> Vec<Site> {
    let navigation = context.navigation();
    let tokens = navigation.token_run(&caller.module);
    let text = caller.module.document.text();
    let mut sites = Vec::new();
    for open in 0..tokens.len() {
        if tokens[open].kind != TokenKind::LParen || !body.contains(tokens[open].range.start()) {
            continue;
        }
        let Some(close) = matching_group_end(&tokens, open) else {
            continue;
        };
        let Some(callee_token) = callee_token_of(&tokens, open, close) else {
            continue;
        };
        let callee_range = tokens[callee_token].range;
        if !body.contains(callee_range.start()) {
            continue;
        }
        // Nested callables own their calls; deriving the enclosing callable
        // from the callee token is the one filter that keeps them out.
        let Some(enclosing) =
            enclosing_callable(snapshot, surface, &caller.module, callee_range.start())
        else {
            continue;
        };
        if enclosing.id != caller.id {
            continue;
        }
        let Some(target) = resolve_callee(
            snapshot,
            context,
            surface,
            &caller.module,
            &tokens,
            callee_token,
            text,
        ) else {
            continue;
        };
        sites.push(Site {
            caller: caller.clone(),
            target,
            module: Arc::clone(&caller.module),
            range: callee_range,
        });
    }
    sites.extend(accessor_access_sites(
        snapshot, context, surface, caller, body,
    ));
    sites.extend(super_accessor_sites(
        snapshot, context, surface, caller, body,
    ));
    sites
}

/// Property accesses that name an accessor are call sites too: a read calls the
/// getter and a write the setter. The call-parenthesis pass above already
/// resolves `receiver.name(...)`; element calls and bare property accesses are
/// resolved here through the same navigation anchor.
fn accessor_access_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    caller: &Callable,
    body: TextRange,
) -> Vec<Site> {
    let navigation = context.navigation();
    let tokens = navigation.token_run(&caller.module);
    let mut sites = Vec::new();
    for index in 0..tokens.len() {
        let token = &tokens[index];
        if !body.contains(token.range.start()) {
            continue;
        }
        let member = token.kind == TokenKind::Ident
            && index > 0
            && matches!(
                tokens[index - 1].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            );
        let element = token.kind == TokenKind::String
            && index > 0
            && tokens[index - 1].kind == TokenKind::LBracket
            && tokens
                .get(index + 1)
                .is_some_and(|token| token.kind == TokenKind::RBracket);
        if !member && !element {
            continue;
        }
        // A member call is already the parenthesis pass's edge.
        if member
            && tokens
                .get(index + 1)
                .is_some_and(|token| token.kind == TokenKind::LParen)
        {
            continue;
        }
        let position = to_lsp_position(&caller.module.document, token.range.start());
        let Some(anchor) = navigation.anchor(&caller.module.uri, position) else {
            continue;
        };
        let Some(target) = callable_from_anchor_in(snapshot, navigation, &anchor, surface) else {
            continue;
        };
        if target.accessor.is_none() {
            continue;
        }
        let Some(enclosing) =
            enclosing_callable(snapshot, surface, &caller.module, token.range.start())
        else {
            continue;
        };
        if enclosing.id != caller.id {
            continue;
        }
        sites.push(Site {
            caller: caller.clone(),
            target,
            module: Arc::clone(&caller.module),
            range: token.range,
        });
    }
    sites
}

/// `super.name` accessor accesses: the navigation anchor cannot read `super`,
/// so the base member is proved through the heritage chain (the call form is
/// the parenthesis pass's job).
fn super_accessor_sites(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    caller: &Callable,
    body: TextRange,
) -> Vec<Site> {
    let navigation = context.navigation();
    let tokens = navigation.token_run(&caller.module);
    let text = caller.module.document.text();
    let mut sites = Vec::new();
    for index in 0..tokens.len() {
        if tokens[index].kind != TokenKind::Ident
            || !body.contains(tokens[index].range.start())
            || token_text(text, tokens[index].range) != "super"
        {
            continue;
        }
        let Some(dot) = tokens.get(index + 1) else {
            continue;
        };
        let Some(member) = tokens.get(index + 2) else {
            continue;
        };
        if !matches!(dot.kind, TokenKind::Dot | TokenKind::QuestionDot)
            || member.kind != TokenKind::Ident
        {
            continue;
        }
        if call_paren_after(&tokens, index + 2).is_some() {
            continue;
        }
        let Some(target) =
            super_target(snapshot, context, surface, &caller.module, index + 2, text)
        else {
            continue;
        };
        if target.accessor.is_none() {
            continue;
        }
        let Some(enclosing) =
            enclosing_callable(snapshot, surface, &caller.module, member.range.start())
        else {
            continue;
        };
        if enclosing.id != caller.id {
            continue;
        }
        sites.push(Site {
            caller: caller.clone(),
            target,
            module: Arc::clone(&caller.module),
            range: member.range,
        });
    }
    sites
}

/// Resolve one call callee token to the callable it names.
fn resolve_callee(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    tokens: &[Token],
    callee: usize,
    text: &str,
) -> Option<Callable> {
    let navigation = context.navigation();
    // `super.m(...)`: the navigation core does not bind `super`, but the base
    // member is still a provable declaration through the enclosing class's
    // heritage clause.
    if let Some((head, _)) = identifier_chain(tokens, callee)
        && token_text(text, tokens[head].range) == "super"
    {
        return super_target(snapshot, context, surface, module, callee, text);
    }
    let position = to_lsp_position(&module.document, tokens[callee].range.start());
    let anchor = navigation.anchor(&module.uri, position)?;
    callable_from_anchor_in(snapshot, navigation, &anchor, surface)
}

/// The base callable a `super` call names: `super.m(...)` reaches the nearest
/// ancestor declaring `m`, and `super(...)` the direct base constructor.
fn super_target(
    snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    callee: usize,
    text: &str,
) -> Option<Callable> {
    let parsed = parsed_module(snapshot, module)?;
    let items = &parsed.output.module.items;
    let walk = walk_items(items);
    let tokens = context.navigation().token_run(module);
    let offset = tokens.get(callee)?.range.start();
    let class = innermost_class(&walk, offset)?;
    let class_decl = surface.declaration_at(module, class.item.name_range?)?;
    // A bare `super(...)` is the direct base's constructor call; a `super.name`
    // is a member access resolved through the base lineage.
    if call_paren_after(&tokens, callee).is_some()
        && token_text(text, tokens[callee].range) == "super"
    {
        let base = extends_base(surface, &class_decl)?;
        let parsed = parsed_module(snapshot, &base.module)?;
        return callable_of_declaration(surface, &base.module, &parsed.output.module.items, &base);
    }
    let name = token_text(text, tokens.get(callee)?.range);
    let (base, member) = nearest_super_member(surface, &class_decl, name)?;
    if member.kind != ItemKind::Function {
        // A same-named field shadows the ancestor's member: `super.name` reads
        // the field (or errors), it does not call the shadowed declaration.
        return None;
    }
    let member = match member_item_accessor(snapshot, &member) {
        Some(_) => {
            let wanted = if write_context(&tokens, callee) {
                Accessor::Set
            } else {
                Accessor::Get
            };
            ancestor_accessor(snapshot, surface, &base, name, wanted)?
        }
        None => member,
    };
    let parsed = parsed_module(snapshot, &member.module)?;
    callable_of_declaration(
        surface,
        &member.module,
        &parsed.output.module.items,
        &member,
    )
}

// --------------------------------------------------------------- accessors ---

/// Whether the token at `index` is written through: a plain or compound
/// assignment, a prefix/postfix increment, or the same through a string-key
/// element access (`box['value'] = 1`).
///
/// Destructuring and `for…in/of` assignment targets are not classified; the
/// getter keeps them as reads rather than inventing a setter edge.
fn write_context(tokens: &[Token], index: usize) -> bool {
    let mut after = index + 1;
    if tokens
        .get(after)
        .is_some_and(|token| token.kind == TokenKind::RBracket)
    {
        after += 1;
    }
    tokens.get(after).is_some_and(|token| {
        matches!(
            token.kind,
            TokenKind::Eq
                | TokenKind::PlusEq
                | TokenKind::MinusEq
                | TokenKind::StarEq
                | TokenKind::SlashEq
                | TokenKind::PercentEq
                | TokenKind::AmpEq
                | TokenKind::PipeEq
                | TokenKind::CaretEq
                | TokenKind::LtLtEq
                | TokenKind::GtGtEq
                | TokenKind::GtGtGtEq
                | TokenKind::StarStarEq
                | TokenKind::AmpAmpEq
                | TokenKind::PipePipeEq
                | TokenKind::QuestionQuestionEq
                | TokenKind::PlusPlus
                | TokenKind::MinusMinus
        )
    }) || prefix_update(tokens, index)
}

/// Whether the member access ending at `index` is the operand of a prefix
/// `++`/`--`: `++box.value` (chain head) and `++box['value']` (element
/// receiver) alike. The operator sits before the receiver chain, not before
/// the member token, so a plain `tokens[index - 1]` test misses both.
fn prefix_update(tokens: &[Token], index: usize) -> bool {
    let mut head = index;
    loop {
        let before = head;
        if head >= 2 {
            match tokens[head - 1].kind {
                TokenKind::Dot | TokenKind::QuestionDot
                    if matches!(
                        tokens[head - 2].kind,
                        TokenKind::Ident | TokenKind::RParen | TokenKind::RBracket
                    ) =>
                {
                    head -= 2;
                }
                TokenKind::LBracket => head -= 2,
                _ => {}
            }
        }
        if head == before {
            let closer = matches!(
                tokens.get(head).map(|token| token.kind),
                Some(TokenKind::RBracket | TokenKind::RParen)
            );
            if !closer {
                break;
            }
            let Some(open) = matching_group_start(tokens, head) else {
                break;
            };
            if open == 0 {
                break;
            }
            head = open - 1;
        }
    }
    head > 0
        && matches!(
            tokens[head - 1].kind,
            TokenKind::PlusPlus | TokenKind::MinusMinus
        )
}

// ------------------------------------------------------------- call shapes ---

/// The callee token of the call whose argument list is `[open, close]`: the
/// last name before the type-argument list when the source wrote one
/// (`id<number>(1)`), otherwise the one [`call_callee_end`] reads.
fn callee_token_of(tokens: &[Token], open: usize, close: usize) -> Option<usize> {
    if open > 0 && tokens[open - 1].kind == TokenKind::Gt {
        let start = type_arguments_start(tokens, open - 1)?;
        let end = start.checked_sub(1)?;
        return (tokens[end].kind == TokenKind::Ident).then_some(end);
    }
    call_callee_end(tokens, close)
}

/// The index of the `<` opening the type-argument list closed at `close`.
fn type_arguments_start(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for offset in (0..=close).rev() {
        match tokens[offset].kind {
            TokenKind::Gt => depth += 1,
            TokenKind::Lt => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(offset);
                }
            }
            TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace | TokenKind::LParen => {
                return None;
            }
            _ => {}
        }
    }
    None
}

/// The index of the `(` that opens the argument list of the call whose callee
/// ends at `index`, when the token run spells one.
fn call_paren_after(tokens: &[Token], index: usize) -> Option<usize> {
    let mut at = index + 1;
    match tokens.get(at)?.kind {
        TokenKind::LParen => Some(at),
        TokenKind::QuestionDot if tokens.get(at + 1)?.kind == TokenKind::LParen => Some(at + 1),
        TokenKind::Lt => {
            at = type_arguments_end(tokens, at)? + 1;
            (tokens.get(at)?.kind == TokenKind::LParen).then_some(at)
        }
        _ => None,
    }
}

/// The index of the `>` closing the type-argument list opened at `open`.
fn type_arguments_end(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(offset);
                }
            }
            TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace => return None,
            _ => {}
        }
    }
    None
}

/// Whether the identifier token at `index` is the class callee of a `new`
/// construction (`new C(`, `new ns.C<T>(`).
fn construct_call_at(text: &str, tokens: &[Token], index: usize) -> bool {
    let Some((head, _)) = identifier_chain(tokens, index) else {
        return false;
    };
    if head == 0 || call_paren_after(tokens, index).is_none() {
        return false;
    }
    token_text(text, tokens[head - 1].range) == "new"
}

// ------------------------------------------------------------------ items ---

struct ItemRef<'a> {
    item: &'a Item,
    parent: Option<&'a Item>,
}

fn walk_items(items: &[Item]) -> Vec<ItemRef<'_>> {
    fn walk<'a>(items: &'a [Item], parent: Option<&'a Item>, out: &mut Vec<ItemRef<'a>>) {
        for item in items {
            out.push(ItemRef { item, parent });
            walk(&item.members, Some(item), out);
        }
    }
    let mut out = Vec::new();
    walk(items, None, &mut out);
    out
}

fn parsed_module(
    snapshot: &AnalysisSnapshot,
    module: &Arc<LoadedModule>,
) -> Option<Arc<ParsedFile>> {
    let file_id = snapshot.file_id_for_path(&module.path)?;
    snapshot.parse_id(file_id)
}

/// The innermost callable whose body contains `offset`.
fn enclosing_callable(
    snapshot: &AnalysisSnapshot,
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    offset: TextPosition,
) -> Option<Callable> {
    let parsed = parsed_module(snapshot, module)?;
    let items = &parsed.output.module.items;
    let walk = walk_items(items);
    let mut best: Option<(u32, Callable)> = None;
    for hit in &walk {
        let (kind, body) = match hit.item.kind {
            ItemKind::Function if hit.item.name_range.is_some() => {
                let parent = hit.parent.map(|parent| parent.kind);
                let kind = if hit.item.name.as_deref() == Some("constructor") {
                    CallableKind::Constructor
                } else if matches!(
                    parent,
                    Some(ItemKind::Class | ItemKind::Struct | ItemKind::Interface)
                ) {
                    CallableKind::Method
                } else {
                    CallableKind::Function
                };
                (kind, hit.item.body_range)
            }
            ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
                if hit.item.name_range.is_some() =>
            {
                match callable_initializer(hit, &walk) {
                    Some((body, range)) => (CallableKind::Callable, body.or(Some(range))),
                    None => continue,
                }
            }
            _ => continue,
        };
        let Some(body) = body else {
            continue;
        };
        if !body.contains(offset) {
            continue;
        }
        let Some(declaration) = hit
            .item
            .name_range
            .and_then(|range| surface.declaration_at(module, range))
        else {
            continue;
        };
        let Some(callable) = callable_of_declaration(surface, module, items, &declaration) else {
            continue;
        };
        if callable.id.kind != kind {
            continue;
        }
        let span = u32::from(body.end()) - u32::from(body.start());
        if best
            .as_ref()
            .is_none_or(|(best_span, _)| span <= *best_span)
        {
            best = Some((span, callable));
        }
    }
    best.map(|(_, callable)| callable)
}

// ------------------------------------------------------------- projection ---

fn protocol_item(callable: &Callable, snapshot: &AnalysisSnapshot) -> CallHierarchyItem {
    CallHierarchyItem {
        name: callable.name.clone(),
        kind: match callable.accessor {
            Some(_) => SymbolKind::PROPERTY,
            None => callable.id.kind.lsp_kind(),
        },
        tags: None,
        detail: callable.detail.clone(),
        uri: callable.uri(),
        range: to_lsp_range(&callable.module.document, callable.range),
        selection_range: to_lsp_range(&callable.module.document, callable.selection),
        data: Some(
            serde_json::to_value(data_envelope(callable, snapshot))
                .expect("call hierarchy data is serializable"),
        ),
    }
}

fn data_envelope(callable: &Callable, snapshot: &AnalysisSnapshot) -> CallableData {
    let version = snapshot.model_version();
    CallableData {
        v: DATA_VERSION,
        path: callable.id.path.display().to_string(),
        start: callable.id.identity.start().into(),
        end: callable.id.identity.end().into(),
        kind: callable.id.kind.as_str().to_string(),
        accessor: callable
            .accessor
            .map(|accessor| accessor.as_str().to_string()),
        accessor_start: callable
            .accessor
            .map(|_| u32::from(callable.selection.start())),
        accessor_end: callable
            .accessor
            .map(|_| u32::from(callable.selection.end())),
        snapshot: version.snapshot,
        load: load_state_code(version.load),
        structural: version.structural,
        inputs: version.inputs,
    }
}

fn load_state_code(state: crate::analysis::version::LoadState) -> u8 {
    use crate::analysis::version::LoadState;
    match state {
        LoadState::NotAttempted => 0,
        LoadState::Building => 1,
        LoadState::Ready => 2,
        LoadState::Failed => 3,
        LoadState::Cancelled => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_index_of(source: &str, needle: &str) -> usize {
        let tokens = crate::syntax::lex(source).tokens;
        let mut index = None;
        for (offset, token) in tokens.iter().enumerate() {
            if token_text(source, token.range) == needle {
                index = Some(offset);
            }
        }
        index.unwrap_or_else(|| panic!("token {needle:?} not in {source:?}"))
    }

    #[test]
    fn prefix_update_walks_element_and_call_receivers() {
        for source in [
            "++box['a'].b;",
            "--this['a'].b;",
            "++make().value;",
            "--make().value;",
        ] {
            let tokens = crate::syntax::lex(source).tokens;
            let needle = if source.contains(".b;") { "b" } else { "value" };
            assert!(
                write_context(&tokens, token_index_of(source, needle)),
                "{source} is a prefix write"
            );
        }
        let tokens = crate::syntax::lex("box.value + 1;").tokens;
        assert!(
            !write_context(&tokens, token_index_of("box.value + 1;", "value")),
            "a plain read is not a write"
        );
    }
}
