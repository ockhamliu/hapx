//! Signature help (`textDocument/signatureHelp`) over the in-file model
//! (design §10.1, gap plan §P5, task package N6).
//!
//! The innermost enclosing call at the cursor is found by scanning the lexed
//! tokens backwards from the cursor: the first `(` that no `)` between it
//! and the cursor claims is the argument list the cursor sits in (nested
//! calls therefore pick the innermost one). Its callee is the identifier
//! token before the `(` — a reserved-word token (`if (`, `while (`) is not a
//! call, and `f?.(` names the token before the `?.` — and a `new` before the
//! callee makes it a constructor call.
//!
//! **Inference first.** For a non-constructor call the callee expression is
//! queried through the unified inference façade (`expr_type_in_file`, task
//! N6): a plain `f(` is queried at the callee token, a member callee
//! (`obj.f(`, `this.f(`, `<Type>.f(`, `o?.f(`) at the `.`/`?.` token, so the
//! query sees the member access itself. The inferred answer serves the call
//! only when it is a function type that is not a recovery sentinel. Among the
//! member callees that holds where the receiver resolves to an object literal
//! — written inline, held by a local or module-level declarator, or reached
//! through the members of one:
//!
//! * `obj.f(` resolves the receiver and its member function type,
//!   object-literal methods included;
//! * `this.f(` never infers: only top-level function bodies and declarator
//!   initializers are lowered (task N4), so a call inside a `class`/`struct`
//!   method body has no inference frame and the query answers nothing at all;
//! * `<Type>.f(` does reach the query, but a class/type-name receiver has no
//!   inferred member table, so it answers `unknown`;
//! * `o?.f(` types the receiver as a union with `undefined`, which is not a
//!   callable signature (gap plan §9.13 leftovers).
//!
//! The last three shapes therefore take the declaration fallback below. That
//! fallback reads the **receiver's identity** first: a member callee's
//! declaration is the one the navigation core proves for the member position
//! ([`member_callee_declaration`]), so a `struct`/`class` method the receiver
//! really has wins over the file's first same-named declaration — the shape a
//! `this.` call in an ArkUI component body reaches, where no inference frame
//! exists — and the name-keyed first-declaration match survives
//! only for a member the core cannot place. Locked by
//! `member_callees_resolve_the_receiver_only_when_inference_has_a_frame` and
//! `member_callee_declarations_follow_the_receiver_identity`.
//!
//! When the query answers a function type, each parameter is rendered from the
//! POD façade: `name: type` with the inferred type display, and the
//! declaration's source span supplies the surface syntax the type core erases
//! *inside that span* (`...` rest markers, `?` optional markers) as well as
//! the display for parameters inference cannot type (object-literal methods
//! are lowered with untyped parameters). The signature label reuses the
//! matched declaration's lossless text — preserving a `<T>` type-parameter
//! list — and is otherwise rebuilt from the callee and the inferred
//! parameters.
//!
//! **Parameter labels vs the reference.** The reference signature help
//! (TS 4.9.5, which DevEco's ETS service wraps) never prints a parameter's
//! initializer: a defaulted parameter renders as `x?: T`, the marker that
//! makes the argument optional at the call site (gap plan §9.16 P2 note).
//! On the **single-signature / lowered inference path** this implementation
//! hides the initializer the same way, but it does not synthesize the
//! reference's `?`: the label is `name: type` from the inference POD plus the
//! markers the lowering kept (an explicit `?`, an explicit `...`), while a
//! default lives in the parameter pattern's initializer, past the end of the
//! lowered `decl_range` (it ends at the annotation). That path's signature
//! *header* is the lossless declaration text, so it keeps `a: number = 1`
//! verbatim, and its rendering is locked by
//! `inferred_parameter_labels_hide_initializers_while_the_header_keeps_them`.
//! Adding the reference's `?` would mean extending the inference POD or
//! rebuilding the labels — a behavior change deliberately left as an N6
//! follow-up instead of being made in a doc-consistency pass. A **nominal
//! overload candidate** and the SDK surface path are not subject
//! to that rule: both present the declaration's own parameter text verbatim —
//! `a: number = 1`, initializer included — because both render the same
//! declared surface instead of the instantiated displays.
//!
//! **Overload group.** Three sources reach this feature through the shared
//! inference query, not through a feature-local rule: a same-scope `function`
//! overload group, a class **method** group and a
//! **constructor** group. [`crate::analysis::infer::TypeAt::overloads`]
//! carries every candidate the query modelled and the candidate the
//! deterministic selection chose with the call's own argument types. The three
//! are rendered by the same path, so they agree on how many signatures are
//! presented (every candidate, in source order) and on `activeSignature` (the
//! query's selection).
//!
//! A constructor group answers when its declaration is a **project** one —
//! this document's own class or a class declared in another project file
//!  — which the group itself records
//! ([`TypeOverloadAt::origin`](crate::analysis::infer::TypeOverloadAt::origin),
//! the shared model's project/SDK fact: a file the SDK owns answers `Sdk`,
//! whether that file is an ambient/global area or an `@ohos.*`/`@hms.*`/kit
//! module). A class the SDK declares keeps the surface path below, and a
//! project class with no bodyless constructor has no group at all, so the
//! structural single signature answers. The route therefore never asks whether
//! *this* document is the one that declares the callee.
//!
//! The **labels** of every source are the declaration's own text.
//! A candidate the query lowered from a declaration in this file — the
//! same-scope `function` case — carries its declaration's parameter spans, so
//! [`overload_label`] recovers the declaration's lossless header. A nominal
//! receiver candidate's
//! [`CallOverloadCandidate::def`](crate::analysis::infer::CallOverloadCandidate::def)
//! is `None` (a class method or constructor is not a lowered body in this map),
//! but the candidate carries the declaration's rendered surface text as data —
//! [`CallOverloadCandidate::declared`](crate::analysis::infer::CallOverloadCandidate::declared),
//! read from the same surface the SDK path consumes — so its
//! [`TypeSignatureAt::label`](crate::analysis::infer::TypeSignatureAt::label)
//! holds the declaration's header (`run(value: number)`) and each
//! [`TypeParamAt::declared`](crate::analysis::infer::TypeParamAt::declared)
//! holds the declared parameter text (`value: number`). The declaration's
//! *text* travels rather than a span because a nominal declaration may live in
//! another module, where a span into this document would name the wrong bytes.
//!
//! Where the declared text and the instantiated display coincide — a
//! non-generic, non-defaulted parameter — the nominal candidate and the
//! lowered `function` group render identical labels. Where they do not, there is
//! still one source of truth, the declaration, rendered by two readers: the
//! nominal candidate presents the declaration surface (`a: number = 0`), which
//! is also what the SDK surface presents, while the lowered path renders the
//! instantiated display and hides a default initializer (`a: number`, per the
//! paragraph above).
//!
//! The declaration text is presented only when it is faithful for the
//! candidate's own instantiation: a directly referenced generic receiver
//! (`Box<number>`'s `m(x: T)`) substitutes the reference's type arguments into
//! the declaration text, so the candidate presents `m(x: number)`.
//! A type parameter the substitution cannot reach (an inline
//! `new Box<number>()`, a partly applied `Pair<number>`) or one the surface
//! reader keeps verbatim (`keyof T`, a conditional type, an indexed access)
//! drops the text and falls back deterministically to the rebuilt
//! `callee(parameters)` label under the instantiated displays — the same
//! fallback a lowered candidate with no recoverable declaration span uses.
//!
//! A fail-closed outcome (`ambiguous`, `no-match`, an undecidable relation, an
//! exhausted budget) leaves `activeSignature` at the first candidate for both
//! sources: the group is shown, but no choice is invented.
//!
//! **Declaration fallback.** A missing lowered type, an `error`/`unknown`
//! receiver, or a non-function callee keeps the previous behavior: the
//! declaration is matched structurally by name, in source order, like the
//! resolver's anchor rule — the first function/method item spelling the
//! callee name (a `.property` callee matches by property name), or for
//! `new` the `constructor` member of the first class/struct spelling the
//! callee name — and the signature label is the lossless source text from
//! the declaration name through the recorded parameter list's closing
//! parenthesis. A structural match presents one signature. A **constructor**
//! call is the one shape whose structural match the query's group supersedes:
//! when the query modelled a constructor group for a **project** class — this
//! document's or another project file's — the group answers
//! instead of the single first `constructor` member; a class that declares no
//! bodyless constructor (an implementation-only one) has no group and keeps the
//! structural single signature, and a class the SDK owns keeps the surface
//! path below. A group the query modelled never reaches this fallback otherwise.
//!
//! **SDK surface fallback.** When neither inference nor the in-file
//! structural match answers, the callee is resolved through the shared
//! resolver in [`crate::analysis::sdk_surface`]: an ambient component call
//! (`Text(`) uses the declared call signatures of the interface its
//! `declare const` binds, and a member call (`hilog.info(`,
//! `new Gauge(`) uses the declaration's own member or `constructor`
//! signatures. Here overloads *do* exist — every declared signature is
//! presented, in declaration order — and `activeSignature` is chosen by the
//! **same** [`crate::analysis::ty::overload::rank_shapes`] ordering the
//! inference query applies (exact arity, then fewest omitted optional
//! parameters, then a fixed list over a rest one); a presentation tie keeps
//! the first viable signature, and each parameter label carries the
//! declaration's own `?`, `...`, and initializer text. A surface the resolver
//! could not fully traverse is reported as incomplete rather than guessed.
//!
//! **The facade owns the written-callee signature set.** A plain callee name is
//! resolved through [`Semantics::signatures_of_callee`]: the surface's one
//! name→declaration rule resolves the group, and
//! [`Semantics::signature_of`](crate::analysis::semantics::Semantics::signature_of)
//! answers each declaration, so the feature does not re-derive overloads. The
//! member-callee and constructor paths keep the request surface's projection
//! because the projected signature carries substituted generic heritage, which
//! a bare declaration site does not; both read the facade's one session.
//!
//! `activeParameter` counts top-level commas — not inside a nested `()`,
//! `[]`, or `{}` opened after the call's `(` — between the `(` and the
//! cursor, on byte offsets converted from the UTF-16 LSP position, and
//! clamped to the last declared parameter so rest parameters and extra
//! arguments stay on the last one. A call with no declared parameters
//! reports no active parameter.
//!
//! Boundary behavior: no enclosing call, an unsupported callee, a callee
//! without any structural or inferred signature, or a cursor inside a
//! comment, string, or template text all answer `null`.

use std::sync::Arc;

use super::request::RequestContext;
use super::resolver::is_reserved_word;
use crate::analysis::applicability::{ApplicabilitySession, CandidateVerdict};
use crate::analysis::infer::{TypeOverloadAt, TypeParamAt, expr_type_in_file};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::sdk_surface::{ProtectionFacts, SurfaceDecl, SurfaceSignature};
use crate::analysis::semantics::{Semantics, SignatureSet, Signatures};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::overload::{CandidateShape, OverloadBudget, ParamShape, rank_shapes};
use crate::syntax::ast::{FunctionSignature, Item, ItemKind, Parameter};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};

/// The innermost call found around the cursor: the source text, the token
/// stream, the callee name and its token index, the opening paren, and the
/// byte offset the cursor resolved to.
struct CallSite<'a> {
    text: &'a str,
    tokens: &'a [Token],
    callee: &'a str,
    callee_index: usize,
    open: usize,
    offset: u32,
}

/// `textDocument/signatureHelp` for `uri`: the signature of the innermost
/// enclosing call at `position`, or `None` when the cursor is not inside a
/// call with an inferred or structural signature in this file.
pub fn signature_help(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::SignatureHelp> {
    let doc = snapshot.document(uri)?;
    // The caret — the clamped offset and the request's single lex of this
    // document — comes from the request context; the backwards scan below is
    // this feature's own algorithm over that token stream.
    let context = RequestContext::new(snapshot);
    let semantics = context.semantics();
    let applicable = context.applicability(uri);
    let caret = context.caret(doc, position);
    let text = caret.text();
    let tokens = caret.tokens();
    let offset = u32::from(caret.offset());
    if in_comment(text, tokens, offset) || in_string_or_template(tokens, offset) {
        return None;
    }
    let open = enclosing_call_open_paren(tokens, offset)?;
    let (callee, constructor, callee_index) = call_callee(text, tokens, open)?;
    let site = CallSite {
        text,
        tokens,
        callee,
        callee_index,
        open,
        offset,
    };
    // The declaration match serves both paths: it labels the inferred
    // signature losslessly and answers alone when inference has no function
    // type for the callee.
    let parsed = snapshot.parse_uri(uri)?;
    let declaration =
        member_callee_declaration(&context, doc, uri, &site, &parsed.output.module.items).or_else(
            || find_signature_declaration(&parsed.output.module.items, callee, constructor),
        );
    if !constructor
        && let Some(help) = inferred_signature_help(
            snapshot,
            uri,
            &site,
            declaration,
            &parsed.output.module.items,
        )
    {
        return Some(help);
    }
    // A constructor call is the one shape whose structural match the query's
    // group supersedes. The group answers whenever the shared query modelled a
    // **project** declaration's constructor — this document's own class, or one
    // declared in another project file — with every bodyless
    // candidate in declaration order, labelled with the declaration's own text,
    // and the selection the query already made with the call's argument types.
    // Which of the two sources declared it is not a question for this layer:
    // the group carries its declaration's origin ([`TypeOverloadAt::origin`],
    // the shared model's project/SDK fact), so the route never asks "is this
    // document the one that declares the name?". A class the SDK owns —
    // ambient or an `@ohos.*`/`@hms.*`/kit module — keeps the surface path
    // below, whose presentation rule is its own, and a
    // class that declares no bodyless constructor — an implementation-only one
    // — has no group, so the structural single signature still answers.
    if constructor
        && let Some(overloads) = constructor_overloads(snapshot, uri, &site)
        && overloads.origin.is_project()
    {
        return Some(overload_signature_help(
            &site,
            &parsed.output.module.items,
            &overloads,
        ));
    }
    // Fallback: the structural declaration match and its lossless labels.
    if let Some(declaration) = declaration
        && let Some(signature) = declaration.signature.as_ref()
    {
        return Some(lsp_types::SignatureHelp {
            signatures: vec![signature_information(text, declaration, signature)],
            active_signature: Some(0),
            active_parameter: active_parameter(tokens, open, offset, signature.parameters.len()),
        });
    }
    // Last: the SDK surface. The callee's declaration (an ambient/global or
    // imported SDK name, a method of such a type, or an ambient class
    // constructor) supplies every overload signature it declares.
    sdk_signature_help(&semantics, applicable.as_ref(), uri, &site, constructor)
}

/// The signature help of the last resort: the callee's declaration through the
/// shared SDK surface. `hilog.info(` resolves the receiver's member, `Text(`
/// the value's annotated interface's call signatures, and `new Gauge(` the
/// class's declared constructors. All overloads are presented with their
/// parameter names, optional/rest markers and defaults; `activeSignature`
/// picks the first overload that can accept the arguments typed so far and
/// `activeParameter` is the top-level comma index clamped to that signature.
fn sdk_signature_help(
    semantics: &Semantics<'_, '_>,
    applicable: Option<&ApplicabilitySession<'_, '_>>,
    uri: &str,
    site: &CallSite<'_>,
    constructor: bool,
) -> Option<lsp_types::SignatureHelp> {
    let main = semantics.graph().load_uri(uri)?;
    if !constructor && member_receiver_end(site).is_none() {
        // A written callee name (an ambient value, an imported function) is the
        // facade's callee signature question: it resolves the declaration group
        // with the surface's one name→declaration rule and asks
        // `Semantics::signature_of` for each declaration.
        let Some(Signatures::Set(set)) = semantics.signatures_of_callee(&main, site.callee) else {
            return None;
        };
        let declarations = callee_signature_declarations(semantics, &main, site.callee);
        let mut help = signature_help_from_facade(site, &set);
        augment_signature_help(applicable, &mut help, &declarations);
        return Some(help);
    }
    let surface = semantics.surface();
    let (mut help, declarations) = if constructor {
        let signatures = surface.constructor_signatures(&main, site.callee)?;
        let declarations = surface.constructor_signature_declarations(&main, site.callee);
        (
            signature_help_from_surface(site, &signatures.signatures),
            declarations,
        )
    } else {
        // A member callee (`hilog.info(`, `Text('x').id('a').fontSize(`): the
        // receiver expression is projected to its declared type and the member's
        // declared overloads are read from *that* type. This is the same
        // projection `definition` and completion consume, so a multi-segment
        // chain reaches the same declaration everywhere. The projection carries
        // substituted generic heritage, which the raw declaration site does not;
        // it therefore stays a surface read on the request's one surface.
        let receiver_end = member_receiver_end(site)?;
        let projected = surface.project_expression(&main, site.text, site.tokens, receiver_end)?;
        let member = projected.members.member(site.callee)?.clone();
        // A field whose declared type is a function type has no callable
        // overload list of its own; the projection synthesizes that signature,
        // and that fallback is the pre- behavior a client depends on.
        let signatures = if member.signatures.is_empty() {
            projected
                .member_call_signatures(site.callee)
                .map(|surface| surface.signatures)
                .unwrap_or_default()
        } else {
            member.signatures.clone()
        };
        if signatures.is_empty() {
            return None;
        }
        let declarations = surface.call_signature_declarations(&member.declaration);
        (signature_help_from_surface(site, &signatures), declarations)
    };
    augment_signature_help(applicable, &mut help, &declarations);
    Some(help)
}

/// The declarations behind a written callee's facade signature set, in the
/// surface's traversal order.
fn callee_signature_declarations(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    callee: &str,
) -> Vec<SurfaceDecl> {
    let surface = semantics.surface();
    let mut declarations = Vec::new();
    for declaration in surface.resolve_group_in(module, callee) {
        let overloads = surface.call_signature_declarations(&declaration);
        if overloads.is_empty() {
            declarations.push(declaration);
        } else {
            declarations.extend(overloads);
        }
    }
    declarations
}

/// Mark each overload with its own applicability.
///
/// Every overload keeps its own verdict: one available overload never makes an
/// unavailable sibling look usable, and an all-unavailable group is marked on
/// every signature. When the surface's aligned declaration list and the
/// rendered signature list disagree, the group verdict is applied to the whole
/// list — the honest fallback; it is never guessed per index.
fn augment_signature_help(
    applicable: Option<&ApplicabilitySession<'_, '_>>,
    help: &mut lsp_types::SignatureHelp,
    declarations: &[SurfaceDecl],
) {
    let Some(session) = applicable else {
        return;
    };
    if declarations.is_empty() {
        return;
    }
    let aligned = declarations.len() == help.signatures.len();
    let group_facts = session.evaluate_group(declarations, &ProtectionFacts::default());
    let mut excluded = vec![false; help.signatures.len()];
    for (index, signature) in help.signatures.iter_mut().enumerate() {
        let facts = if aligned {
            let declaration = &declarations[index];
            if !session.is_sdk_declaration(declaration) {
                continue;
            }
            session.evaluate_group(
                std::slice::from_ref(declaration),
                &ProtectionFacts::default(),
            )
        } else if declarations
            .iter()
            .any(|declaration| session.is_sdk_declaration(declaration))
        {
            group_facts.clone()
        } else {
            continue;
        };
        match facts.verdict {
            CandidateVerdict::Excluded => {
                excluded[index] = true;
                signature.documentation = Some(lsp_types::Documentation::String(format!(
                    "Not available in the current project: {}",
                    facts.notes.join("; ")
                )));
            }
            CandidateVerdict::Conditional => {
                signature.documentation = Some(lsp_types::Documentation::String(format!(
                    "Conditionally available: {}",
                    facts.notes.join("; ")
                )));
            }
            CandidateVerdict::Available | CandidateVerdict::Unknown => {}
        }
    }
    // Active selection prefers a usable overload when the argument-count
    // selection landed on an excluded one.
    if let Some(active) = help.active_signature {
        let index = active as usize;
        if excluded.get(index).copied().unwrap_or(false)
            && let Some(next) = excluded.iter().position(|excluded| !excluded)
        {
            help.active_signature = Some(u32::try_from(next).unwrap_or(active));
        }
    }
}

/// The same LSP projection for the facade's callee signature set: labels and
/// parameters are already the declaration's rendered surface, so this only
/// projects the POD into protocol types and selects the active overload with
/// the shared ranking.
fn signature_help_from_facade(site: &CallSite<'_>, set: &SignatureSet) -> lsp_types::SignatureHelp {
    let labels: Vec<lsp_types::SignatureInformation> = set
        .signatures()
        .iter()
        .map(|signature| {
            let parameters = signature
                .parameters()
                .iter()
                .map(|parameter| lsp_types::ParameterInformation {
                    label: lsp_types::ParameterLabel::Simple(parameter.label().to_string()),
                    documentation: None,
                })
                .collect();
            lsp_types::SignatureInformation {
                label: callee_label(site, signature.label()),
                documentation: None,
                parameters: Some(parameters),
                active_parameter: None,
            }
        })
        .collect();
    let shapes: Vec<CandidateShape> = set
        .signatures()
        .iter()
        .map(|signature| CandidateShape {
            params: signature
                .parameters()
                .iter()
                .map(|parameter| ParamShape {
                    optional: parameter.optional(),
                    rest: parameter.rest(),
                })
                .collect(),
        })
        .collect();
    let arguments = argument_count(site.tokens, site.open, site.offset);
    let active = active_signature_from_shapes(&shapes, arguments);
    let declared = set
        .signatures()
        .get(active)
        .map_or(0, |signature| signature.parameters().len());
    lsp_types::SignatureHelp {
        signatures: labels,
        active_signature: Some(u32::try_from(active).unwrap_or(u32::MAX)),
        active_parameter: active_parameter(site.tokens, site.open, site.offset, declared),
    }
}

/// The last token of the receiver expression the callee is a member of
/// (`hilog` in `hilog.info(`, the `)` of `Text('x')` in
/// `Text('x').fontSize(`), or `None` for a plain call. The shared expression
/// projection walks from that token, so a dotted name, a call result and an
/// ArkUI trailing body all resolve through the same path.
fn member_receiver_end(site: &CallSite<'_>) -> Option<usize> {
    let separator = site.callee_index.checked_sub(1)?;
    if !matches!(
        site.tokens[separator].kind,
        TokenKind::Dot | TokenKind::QuestionDot
    ) {
        return None;
    }
    separator.checked_sub(1)
}

/// The presentation label for one call signature: a nameless call signature's
/// label starts at its `(` (`(value: number): string` for an SDK callable
/// const or an ambient component), so the callee is prefixed to name what is
/// being called. The surface and the facade projections share this rule so the
/// two paths cannot disagree about the prefix.
fn callee_label(site: &CallSite<'_>, label: &str) -> String {
    if label.starts_with('(') {
        format!("{}{}", site.callee, label)
    } else {
        label.to_string()
    }
}

/// The resolved surface's signatures as an LSP [`SignatureHelp`].
fn signature_help_from_surface(
    site: &CallSite<'_>,
    signatures: &[SurfaceSignature],
) -> lsp_types::SignatureHelp {
    let labels: Vec<lsp_types::SignatureInformation> = signatures
        .iter()
        .map(|signature| {
            let label = callee_label(site, &signature.label);
            let parameters = signature
                .parameters
                .iter()
                .map(|parameter| lsp_types::ParameterInformation {
                    label: lsp_types::ParameterLabel::Simple(parameter.label.clone()),
                    documentation: None,
                })
                .collect();
            lsp_types::SignatureInformation {
                label,
                documentation: None,
                parameters: Some(parameters),
                active_parameter: None,
            }
        })
        .collect();
    let arguments = argument_count(site.tokens, site.open, site.offset);
    let active = active_signature(signatures, arguments);
    let declared = signatures.get(active).map_or(0, |sig| sig.parameters.len());
    lsp_types::SignatureHelp {
        signatures: labels,
        active_signature: Some(u32::try_from(active).unwrap_or(u32::MAX)),
        active_parameter: active_parameter(site.tokens, site.open, site.offset, declared),
    }
}

/// The index of the overload that can accept `arguments` arguments.
///
/// The ordering is the **shared** one (`analysis::ty::overload::rank_shapes`):
/// the exact-arity fit first, then the fewest omitted optional parameters,
/// then a fixed parameter list over a rest one. This is the same rule the
/// inference query applies to a project-source group, so an SDK declaration
/// and a project declaration of the same shape select the same candidate.
///
/// Two candidates that tie are a presentation tie, not an ambiguity: every
/// signature is already on screen, so the first viable one is marked active
/// (`activeSignature` must name *some* entry). With no viable fit at all the
/// last rest signature is marked, else the first — the historical surface
/// convention.
fn active_signature(signatures: &[SurfaceSignature], arguments: usize) -> usize {
    if signatures.is_empty() {
        return 0;
    }
    let shapes: Vec<CandidateShape> = signatures
        .iter()
        .map(|signature| CandidateShape {
            params: signature
                .parameters
                .iter()
                .map(|parameter| ParamShape {
                    optional: parameter.optional,
                    rest: parameter.rest,
                })
                .collect(),
        })
        .collect();
    let fallback = signatures
        .iter()
        .rposition(|signature| signature.parameters.iter().any(|parameter| parameter.rest))
        .unwrap_or(0);
    active_signature_from_shapes_with_fallback(&shapes, arguments, fallback)
}

/// [`active_signature`] over shapes alone, with the caller's documented
/// fallback when no signature is viable.
fn active_signature_from_shapes(shapes: &[CandidateShape], arguments: usize) -> usize {
    let fallback = shapes
        .iter()
        .rposition(|shape| shape.params.iter().any(|parameter| parameter.rest))
        .unwrap_or(0);
    active_signature_from_shapes_with_fallback(shapes, arguments, fallback)
}

fn active_signature_from_shapes_with_fallback(
    shapes: &[CandidateShape],
    arguments: usize,
    fallback: usize,
) -> usize {
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    match rank_shapes(shapes, arguments, &mut budget) {
        Ok(ranking) => ranking
            .best
            .or_else(|| ranking.viable.first().copied())
            .unwrap_or(fallback),
        Err(_) => fallback,
    }
}

/// The inference-backed answer for `site`: the queried callee expression's
/// inferred function type rendered with the declaration's surface syntax.
/// `None` when the callee has no lowered type, the type is a recovery
/// sentinel, or it is not a function type — every such case leaves the
/// declaration match in charge.
fn inferred_signature_help(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    site: &CallSite<'_>,
    declaration: Option<&Item>,
    items: &[Item],
) -> Option<lsp_types::SignatureHelp> {
    let file = snapshot.file_id(uri)?;
    let at = expr_type_in_file(snapshot, file, callee_query_offset(site)?)?;
    if at.is_recovery {
        return None;
    }
    // A same-scope overload group: the shared query already ran
    // the deterministic selection with the call's argument types and recorded
    // the chosen candidate, so this feature only renders the group it is
    // handed. A fail-closed outcome (`ambiguous`, `no-match`, …) presents all
    // candidates with the first active rather than inventing a choice.
    if let Some(overloads) = &at.overloads {
        return Some(overload_signature_help(site, items, overloads));
    }
    let signature = at.signature?;
    // The declaration the inferred arity agrees with, if any: it is what makes
    // the presentation lossless — the signature label and any parameter the
    // type core could not name come from the declaration's own source text.
    // Several declarations may share the callee's name (`class Holder` and
    // `class Decoy` both declare `f`); the one whose parameter list has the
    // inferred arity is the one the inferred type came from.
    let declaration = match declaration {
        Some(declaration)
            if declaration
                .signature
                .as_ref()
                .is_some_and(|declared| declared.parameters.len() == signature.params.len()) =>
        {
            Some(declaration)
        }
        other => {
            find_signature_declaration_of_arity(items, site.callee, false, signature.params.len())
                .or(other)
        }
    };
    let declared = declaration
        .and_then(|declaration| {
            declaration
                .signature
                .as_ref()
                .map(|declared| (declaration, declared))
        })
        .filter(|(_, declared)| declared.parameters.len() == signature.params.len());
    let labels = signature
        .params
        .iter()
        .enumerate()
        .map(|(index, param)| {
            // A parameter inference could not name *and* whose own declaration
            // span it could not point at (a member the receiver's declaration
            // answers, whose type-core signature is nameless): read the
            // matching declaration parameter's span, so the label keeps
            // `name: Type` instead of dropping to the bare type. A parameter
            // that has a declared span already uses it below, pattern and all.
            if param.name.is_none()
                && param.decl_range.is_none()
                && let Some((_, declared)) = declared
                && let Some(parameter) = declared.parameters.get(index)
                && let Some(text) = parameter_text(site.text, parameter)
            {
                return text.to_string();
            }
            parameter_label(param, site)
        })
        .collect::<Vec<_>>();
    let parameters = labels
        .iter()
        .map(|label| lsp_types::ParameterInformation {
            label: lsp_types::ParameterLabel::Simple(label.clone()),
            documentation: None,
        })
        .collect();
    // The lossless declaration label wins when it describes the same arity,
    // so surface syntax the type core erases (type parameters) survives.
    let label = declared.map_or_else(
        || format!("{}({})", site.callee, labels.join(", ")),
        |(declaration, declared)| signature_label(site.text, declaration, declared),
    );
    Some(lsp_types::SignatureHelp {
        signatures: vec![lsp_types::SignatureInformation {
            label,
            documentation: None,
            parameters: Some(parameters),
            active_parameter: None,
        }],
        active_signature: Some(0),
        active_parameter: active_parameter(
            site.tokens,
            site.open,
            site.offset,
            signature.params.len(),
        ),
    })
}

/// The inference-backed answer for an overloaded callee: every candidate the
/// shared query modelled, in source order, with the candidate the query
/// selected marked active.
///
/// The label of each candidate is the declaration's own lossless signature
/// text: the nominal candidate's header
/// ([`TypeSignatureAt::label`], which preserves a `<T>` list and the
/// declaration's own parameter spelling), else the item its declared parameter
/// span identifies ([`overload_label`]), else — the last resort — the
/// instantiated parameter displays rebuilt under the callee name.
fn overload_signature_help(
    site: &CallSite<'_>,
    items: &[Item],
    overloads: &TypeOverloadAt,
) -> lsp_types::SignatureHelp {
    let signatures: Vec<lsp_types::SignatureInformation> = overloads
        .signatures
        .iter()
        .map(|signature| {
            let labels: Vec<String> = signature
                .params
                .iter()
                .map(|param| parameter_label(param, site))
                .collect();
            let parameters = labels
                .iter()
                .map(|label| lsp_types::ParameterInformation {
                    label: lsp_types::ParameterLabel::Simple(label.clone()),
                    documentation: None,
                })
                .collect();
            let label = signature
                .label
                .clone()
                .or_else(|| overload_label(site, items, signature))
                .unwrap_or_else(|| format!("{}({})", site.callee, labels.join(", ")));
            lsp_types::SignatureInformation {
                label,
                documentation: None,
                parameters: Some(parameters),
                active_parameter: None,
            }
        })
        .collect();
    let active = overloads.selected.unwrap_or(0);
    let declared = overloads
        .signatures
        .get(active)
        .map_or(0, |signature| signature.params.len());
    lsp_types::SignatureHelp {
        signatures,
        active_signature: Some(u32::try_from(active).unwrap_or(u32::MAX)),
        active_parameter: active_parameter(site.tokens, site.open, site.offset, declared),
    }
}

/// The shared query's constructor overload group for the `new` call at `site`,
/// when it modelled one: every bodyless `constructor` candidate of
/// the callee's class in declaration order, with the candidate the shared
/// selection chose for the call's own argument types.
///
/// `None` when the callee's class declares no bodyless constructor — the query
/// records no group for an implementation-only constructor, which keeps the
/// structural single signature — and when the query reached a recovery
/// sentinel, which leaves the fallbacks in charge.
fn constructor_overloads(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    site: &CallSite<'_>,
) -> Option<TypeOverloadAt> {
    let file = snapshot.file_id(uri)?;
    let at = expr_type_in_file(snapshot, file, callee_query_offset(site)?)?;
    if at.is_recovery {
        return None;
    }
    at.overloads
}

/// The lossless declaration label for one overload candidate lowered from this
/// file: the item whose parameter list contains the candidate's first declared
/// parameter span.
///
/// The candidates are bodyless signatures, so each has its own `(...)` span and
/// the containment is unique. `None` for a candidate with no declared span
/// (a zero-parameter signature, or one lowered through the token path), which
/// leaves the rebuilt label in charge. A nominal candidate never reaches this:
/// its declaration's header is already carried as data
/// ([`TypeSignatureAt::label`]), so the caller reads it first.
fn overload_label(
    site: &CallSite<'_>,
    items: &[Item],
    signature: &crate::analysis::infer::TypeSignatureAt,
) -> Option<String> {
    let first = signature.params.iter().find_map(|param| param.decl_range)?;
    let item = items.iter().find(|item| {
        item.kind == ItemKind::Function
            && item.name.as_deref() == Some(site.callee)
            && item
                .signature
                .as_ref()
                .is_some_and(|declared| declared.parameters_range.contains(first.start()))
    })?;
    let declared = item.signature.as_ref()?;
    Some(signature_label(site.text, item, declared))
}

/// The byte offset the callee's type is queried at: the `.`/`?.` token for a
/// member callee — so the innermost expression containing the offset is the
/// member access the receiver's type is looked up through — and the callee's
/// own token otherwise.
fn callee_query_offset(site: &CallSite<'_>) -> Option<TextPosition> {
    let separator = site
        .callee_index
        .checked_sub(1)
        .and_then(|index| site.tokens.get(index))
        .filter(|token| matches!(token.kind, TokenKind::Dot | TokenKind::QuestionDot));
    let token = separator.unwrap_or_else(|| &site.tokens[site.callee_index]);
    Some(token.range.start())
}

/// One parameter's label. The declared source text answers whenever
/// inference has no usable type for the parameter (object-literal methods
/// lower with untyped parameters) or the pattern binds no single name;
/// otherwise the label is `name: type` from the inferred signature. The
/// declaration's `...` rest marker and `?` optional marker are re-applied on
/// top, since neither is part of type identity.
///
/// The declared text comes from [`TypeParamAt::declared`] when the candidate is
/// a nominal one — the declaration's own parameter spelling, which already
/// carries `...`, `?` and a default — and from the lowered declaration's span
/// ([`TypeParamAt::decl_range`]) otherwise.
fn parameter_label(param: &TypeParamAt, site: &CallSite<'_>) -> String {
    let declared = param
        .declared
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            param
                .decl_range
                .and_then(|range| {
                    site.text
                        .get(u32::from(range.start()) as usize..u32::from(range.end()) as usize)
                })
                .map(str::trim)
                .filter(|text| !text.is_empty())
        });
    let mut label = match (&param.name, param.is_recovery) {
        (Some(name), false) => {
            let optional = declared.is_some_and(is_optional_parameter);
            format!(
                "{name}{}: {}",
                if optional { "?" } else { "" },
                param.display
            )
        }
        (Some(name), true) => {
            declared.map_or_else(|| format!("{name}: {}", param.display), str::to_string)
        }
        (None, _) => declared.map_or_else(|| param.display.clone(), str::to_string),
    };
    // Token-path declarations already carry the marker inside the span.
    if !label.starts_with("...") && is_rest_parameter(site, param.decl_range) {
        label.insert_str(0, "...");
    }
    label
}

/// Whether the declared parameter text marks an optional parameter, e.g.
/// `a?: number`.
fn is_optional_parameter(declared: &str) -> bool {
    declared
        .split(':')
        .next()
        .is_some_and(|head| head.trim_end().ends_with('?'))
}

/// Whether the declared parameter is a rest parameter. The lowering erases
/// the `...` marker, so it is read back from the token stream: either the
/// declaration span starts at the marker (token-path declarations) or the
/// token right before the span does.
fn is_rest_parameter(site: &CallSite<'_>, range: Option<TextRange>) -> bool {
    let Some(range) = range else {
        return false;
    };
    let Some(index) = site
        .tokens
        .iter()
        .position(|token| token.range.start() >= range.start())
    else {
        return false;
    };
    site.tokens[index].kind == TokenKind::Ellipsis
        || index
            .checked_sub(1)
            .is_some_and(|before| site.tokens[before].kind == TokenKind::Ellipsis)
}

/// Index into `tokens` of the innermost `(` unmatched between it and
/// `offset`, or `None` when the cursor is not inside an argument list.
/// Tokens at or after the cursor (including the zero-width `Eof`) are not
/// seen, so a caret directly after `(` counts as inside the call. A `{`
/// reached at bracket depth zero is a block or class body opened before the
/// call: it separates the cursor from any enclosing argument list, so the
/// scan stops — a cursor in a function *body* never finds that function's
/// own parameter list.
fn enclosing_call_open_paren(tokens: &[Token], offset: u32) -> Option<usize> {
    let mut depth = 0u32;
    for (index, token) in tokens.iter().enumerate().rev() {
        if u32::from(token.range.end()) > offset {
            continue;
        }
        match token.kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen => {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            }
            TokenKind::LBrace => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            // An indexer opened before the call does not separate the
            // cursor from an enclosing argument list; keep scanning.
            TokenKind::LBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// The callee of the call opening at `tokens[open]`: its name, whether it is
/// a `new` constructor call, and its token index. An optional call (`f?.(`)
/// names the token before the `?.`; grouped expressions (`(f)(...)`), element
/// accesses (`a[0](...)`), and template tags answer `None`.
fn call_callee<'a>(text: &'a str, tokens: &[Token], open: usize) -> Option<(&'a str, bool, usize)> {
    let mut index = open.checked_sub(1)?;
    let mut optional = false;
    if tokens[index].kind != TokenKind::Ident {
        if tokens[index].kind != TokenKind::QuestionDot {
            return None;
        }
        index = index.checked_sub(1)?;
        optional = true;
        if tokens[index].kind != TokenKind::Ident {
            return None;
        }
    }
    let name = token_text(text, &tokens[index])?;
    if is_reserved_word(name) {
        // `if (`, `while (`, `switch (` ... are keywords, not calls.
        return None;
    }
    let constructor = !optional
        && index
            .checked_sub(1)
            .and_then(|before| tokens.get(before))
            .is_some_and(|token| {
                token.kind == TokenKind::Ident && token_text(text, token) == Some("new")
            });
    Some((name, constructor, index))
}

/// The declaration of a **member callee** the navigation core proves: the
/// `name` of `this.bump(` / `obj.bump(` in the type body the receiver's proof
/// names, matched to that body's own item by its declaration span.
///
/// The name-keyed match below answers the *first* declaration of the name, which
/// is another body's member as soon as two bodies declare it — the
/// `class Holder { f(only: string) }` / `class Decoy { f(a, b, c) }` shape the
/// arity rule was written for, and the ArkUI component shape of,
/// where no inference frame exists for a `struct` method body and the
/// declaration fallback was the only answer. The member's identity is not a
/// second symbol table: it is
/// [`RequestContext::declaration_at`] — the same declaration set `definition`
/// projects — so a signature and a jump cannot name different declarations.
///
/// `None` — keep the name-keyed fallback — for a plain call (`bump(`), for a
/// constructor call (the overload group or the structural class match own that
/// shape), for a name this document declares **once** (the name-keyed match is
/// then the only candidate, so the identity question cannot change the answer
/// and the receiver proofs are not paid for), for a member the core cannot
/// place, and for a declaration in another file: this feature renders an item of
/// *this* document's own outline, and a span from another file must never be
/// matched against it.
fn member_callee_declaration<'a>(
    context: &RequestContext<'_>,
    doc: &crate::text::document::Document,
    uri: &str,
    site: &CallSite<'_>,
    items: &'a [Item],
) -> Option<&'a Item> {
    member_receiver_end(site)?;
    let mut found = Vec::new();
    collect_signature_declarations(items, site.callee, false, &mut found);
    if found.len() < 2 {
        return None;
    }
    let range = site.tokens.get(site.callee_index)?.range;
    // The callee token's start as the protocol position the navigation core
    // takes: the projection edge (`features/lsp_projection`) owns the
    // byte-offset → position direction, so this module never converts one.
    let position = super::lsp_projection::to_lsp_range(doc, range).start;
    let (declaration, _) = context.declaration_at(uri, position)?;
    if declaration.uri != uri {
        return None;
    }
    found
        .into_iter()
        .find(|item| item.name_range == Some(declaration.range))
}

/// The first declaration in source order with a recorded signature matching
/// the callee: a function/method item spelling `name`, or — for constructor
/// calls — the first class/struct spelling `name` that declares a
/// `constructor` member. Nested items are searched depth-first, matching the
/// resolver's anchor order.
fn find_signature_declaration<'a>(
    items: &'a [Item],
    name: &str,
    constructor: bool,
) -> Option<&'a Item> {
    let mut found = Vec::new();
    collect_signature_declarations(items, name, constructor, &mut found);
    found.into_iter().next()
}

/// The declaration named `name` whose parameter list has exactly `arity`
/// parameters — the one an inferred signature of that arity came from when the
/// file declares several same-named functions (`class Holder { f(only: string) }
/// class Decoy { f(a, b, c) }` and a call of `Holder.f`).
fn find_signature_declaration_of_arity<'a>(
    items: &'a [Item],
    name: &str,
    constructor: bool,
    arity: usize,
) -> Option<&'a Item> {
    let mut found = Vec::new();
    collect_signature_declarations(items, name, constructor, &mut found);
    found.into_iter().find(|declaration| {
        declaration
            .signature
            .as_ref()
            .is_some_and(|signature| signature.parameters.len() == arity)
    })
}

/// Every function declaration named `name`, in source order: the file's own
/// items first, then their members (a method or an overload group), each
/// carrying a parameter list.
fn collect_signature_declarations<'a>(
    items: &'a [Item],
    name: &str,
    constructor: bool,
    out: &mut Vec<&'a Item>,
) {
    for item in items {
        let matched = if constructor {
            if matches!(item.kind, ItemKind::Class | ItemKind::Struct)
                && item.name.as_deref() == Some(name)
            {
                item.members.iter().find(|member| {
                    member.kind == ItemKind::Function
                        && member.name.as_deref() == Some("constructor")
                })
            } else {
                None
            }
        } else if item.kind == ItemKind::Function && item.name.as_deref() == Some(name) {
            Some(item)
        } else {
            None
        };
        if let Some(declaration) = matched.filter(|declaration| declaration.signature.is_some()) {
            out.push(declaration);
        }
        collect_signature_declarations(&item.members, name, constructor, out);
    }
}

/// The signature information for `declaration`: the lossless source label
/// from the declaration name through the parameter list's closing `)`, and
/// each parameter's exact source text as its label.
fn signature_information(
    text: &str,
    declaration: &Item,
    signature: &FunctionSignature,
) -> lsp_types::SignatureInformation {
    let parameters = signature
        .parameters
        .iter()
        .map(|parameter| lsp_types::ParameterInformation {
            label: lsp_types::ParameterLabel::Simple(
                text.get(
                    u32::from(parameter.range.start()) as usize
                        ..u32::from(parameter.range.end()) as usize,
                )
                .unwrap_or_default()
                .to_string(),
            ),
            documentation: None,
        })
        .collect();
    lsp_types::SignatureInformation {
        label: signature_label(text, declaration, signature),
        documentation: None,
        parameters: Some(parameters),
        active_parameter: None,
    }
}

/// The lossless signature label: the declaration name through the parameter
/// list's closing parenthesis, so type parameters and other surface syntax
/// the inferred type does not model survive.
fn signature_label(text: &str, declaration: &Item, signature: &FunctionSignature) -> String {
    let start = u32::from(signature.parameters_range.start()) as usize;
    let end = u32::from(signature.parameters_range.end()) as usize;
    let label_start = declaration
        .name_range
        .map(|name| u32::from(name.start()) as usize)
        .unwrap_or(start);
    text.get(label_start..end).unwrap_or_default().to_string()
}

/// One declared parameter's own source text (`a: number`), or `None` when its
/// span does not slice this document.
fn parameter_text<'a>(text: &'a str, parameter: &Parameter) -> Option<&'a str> {
    text.get(u32::from(parameter.range.start()) as usize..u32::from(parameter.range.end()) as usize)
}

/// The active parameter index: top-level commas between `tokens[open]` and
/// `offset`, clamped to the last declared parameter (rest parameters and
/// extra arguments stay on the last one). `None` for a call with no declared
/// parameters.
fn active_parameter(tokens: &[Token], open: usize, offset: u32, declared: usize) -> Option<u32> {
    let last = declared.checked_sub(1)?;
    let commas = count_top_level_commas(tokens, open, offset);
    Some(u32::try_from(commas.min(last)).unwrap_or(u32::MAX))
}

/// The number of top-level commas between `tokens[open]` and `offset`.
fn count_top_level_commas(tokens: &[Token], open: usize, offset: u32) -> usize {
    let mut commas = 0usize;
    let mut depth = 0usize;
    for token in &tokens[open + 1..] {
        if u32::from(token.range.end()) > offset {
            break;
        }
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    break; // the call's own closing `)` (or recovery)
                }
                depth -= 1;
            }
            TokenKind::Comma if depth == 0 => commas += 1,
            _ => {}
        }
    }
    commas
}

/// The number of arguments typed between the call's `(` and the cursor: the
/// top-level comma count plus one, and zero when no argument token precedes
/// the cursor yet. Used only to pick the active overload signature.
fn argument_count(tokens: &[Token], open: usize, offset: u32) -> usize {
    let commas = count_top_level_commas(tokens, open, offset);
    if commas > 0 {
        return commas + 1;
    }
    let typed = tokens[open + 1..]
        .iter()
        .any(|token| token.kind != TokenKind::Eof && u32::from(token.range.end()) <= offset);
    usize::from(typed)
}

/// Whether `offset` is strictly inside a string or template token — template
/// *text* only, since interpolation contents are lexed as separate tokens.
fn in_string_or_template(tokens: &[Token], offset: u32) -> bool {
    tokens.iter().any(|token| {
        matches!(
            token.kind,
            TokenKind::String
                | TokenKind::Template
                | TokenKind::TemplateHead
                | TokenKind::TemplateMiddle
                | TokenKind::TemplateTail
        ) && u32::from(token.range.start()) < offset
            && offset < u32::from(token.range.end())
    })
}

/// Whether `offset` is inside a `//`, `/* */`, or shebang comment. The lexer
/// drops comments, so comment spans are reconstructed from the gaps between
/// tokens, which contain only trivia.
fn in_comment(text: &str, tokens: &[Token], offset: u32) -> bool {
    let offset = offset as usize;
    let mut gap_start = 0usize;
    for token in tokens {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        if start > gap_start && gap_comment_contains(text, gap_start..start, offset) {
            return true;
        }
        gap_start = gap_start.max(end);
    }
    gap_start < text.len() && gap_comment_contains(text, gap_start..text.len(), offset)
}

/// Whether `offset` lies inside a comment within the trivia `gap`.
fn gap_comment_contains(text: &str, gap: std::ops::Range<usize>, offset: usize) -> bool {
    if offset < gap.start || offset >= gap.end {
        return false;
    }
    let bytes = text.as_bytes();
    let mut index = gap.start;
    // A shebang line is lexer trivia at the very start of the file.
    if gap.start == 0 && bytes.starts_with(b"#!") {
        let end = bytes[..gap.end]
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(gap.end);
        if (index..end).contains(&offset) {
            return true;
        }
        index = end;
    }
    while index + 1 < gap.end {
        let comment_end = match (bytes[index], bytes[index + 1]) {
            (b'/', b'/') => bytes[index..gap.end]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(gap.end, |at| index + at),
            (b'/', b'*') => {
                let mut cursor = index + 2;
                loop {
                    if cursor + 1 >= gap.end {
                        break gap.end;
                    }
                    if bytes[cursor] == b'*' && bytes[cursor + 1] == b'/' {
                        break cursor + 2;
                    }
                    cursor += 1;
                }
            }
            _ => {
                index += 1;
                continue;
            }
        };
        if (index..comment_end).contains(&offset) {
            return true;
        }
        index = comment_end.max(index + 1);
    }
    false
}

/// The token's source text; `None` when the range is not on a character
/// boundary, which cannot happen for lexer-produced tokens.
fn token_text<'a>(text: &'a str, token: &Token) -> Option<&'a str> {
    let start = u32::from(token.range.start()) as usize;
    let end = u32::from(token.range.end()) as usize;
    text.get(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::infer::TypeSignatureAt;
    use crate::analysis::ty::DeclOrigin;

    /// One nominal candidate that carries no declaration text
    /// (`label: None`, `declared: None` per parameter, no lowered span either)
    /// and one parameter: the last-resort rebuild — the instantiated displays
    /// under the callee name — answers, deterministically.
    ///
    /// The POD is hand-built, but the shape is not hypothetical: a generic
    /// receiver whose type parameter this instantiation leaves **unbound**
    /// produces exactly it — the inline `new Box<number>()` site, whose receiver
    /// type carries no written argument, so the surface substitutes nothing and
    /// the nominal adapter drops the declaration text
    /// (`overload_selection.rs::a_directly_referenced_generic_instantiation_substitutes_its_declaration_text`
    /// asserts `m(T)` for that row). This unit test pins the same shape one layer
    /// down, where the private renderer is reachable without a fixture.
    #[test]
    fn a_candidate_without_nominal_declaration_text_falls_back_to_the_displays() {
        let lexed = crate::syntax::lex("run(");
        let site = CallSite {
            text: "run(",
            tokens: &lexed.tokens,
            callee: "run",
            callee_index: 0,
            open: 1,
            offset: 4,
        };
        let param = TypeParamAt {
            name: None,
            display: "number".to_string(),
            is_recovery: false,
            decl_range: None,
            declared: None,
            optional: false,
            rest: false,
        };
        assert_eq!(parameter_label(&param, &site), "number");
        let overloads = TypeOverloadAt {
            signatures: vec![TypeSignatureAt {
                label: None,
                params: vec![param],
            }],
            selected: None,
            outcome: "no-match",
            origin: DeclOrigin::Project,
        };
        let help = overload_signature_help(&site, &[], &overloads);
        assert_eq!(help.signatures[0].label, "run(number)");
        assert_eq!(help.active_signature, Some(0));
        assert_eq!(help.active_parameter, Some(0));
    }

    /// The constructor sibling of the test above: a nominal
    /// constructor candidate with no declaration text — the shape a `new` to a
    /// class whose type parameter this instantiation leaves unbound produces —
    /// rebuilds the instantiated displays under the **class** name, and doing so
    /// is deterministic instead of a panic.
    #[test]
    fn a_constructor_candidate_without_declaration_text_falls_back_to_the_displays() {
        let lexed = crate::syntax::lex("new Box(");
        let site = CallSite {
            text: "new Box(",
            tokens: &lexed.tokens,
            callee: "Box",
            callee_index: 1,
            open: 2,
            offset: 8,
        };
        let param = TypeParamAt {
            name: None,
            display: "T".to_string(),
            is_recovery: false,
            decl_range: None,
            declared: None,
            optional: false,
            rest: false,
        };
        assert_eq!(parameter_label(&param, &site), "T");
        let overloads = TypeOverloadAt {
            signatures: vec![TypeSignatureAt {
                label: None,
                params: vec![param],
            }],
            selected: None,
            outcome: "unsupported-shape",
            origin: DeclOrigin::Project,
        };
        let help = overload_signature_help(&site, &[], &overloads);
        assert_eq!(help.signatures[0].label, "Box(T)");
        assert_eq!(help.active_signature, Some(0));
        assert_eq!(help.active_parameter, Some(0));
    }
}
