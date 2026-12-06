//! Protocol-independent inlay-hint facts: the inferred type of a
//! local binding and the declared name of a call argument.
//!
//! # What this module owns, and what it does not
//!
//! It owns **which** hints exist and **where** they are anchored in this
//! crate's coordinates; it owns no type inference and no signature model. The
//! two questions are answered by the shared query that already answers them for
//! hover and signature help ([`crate::analysis::infer::expr_type_in_file`]):
//!
//! * a declarator's inferred type is the **pattern** type the query answers at
//!   the binding name, displayed by the type core's bounded renderer
//!   (`ty::display`), never re-derived here;
//! * a call's parameter names are the **selected** candidate of the callee's
//!   shared signature/overload answer (`TypeAt::signature`, `TypeAt::overloads`
//!   — the same selection `textDocument/signatureHelp` renders), taken from the
//!   declaration the selection names, never from a name-keyed guess. The
//!   shared signature answer erases parameter names for declarations the type
//!   core does not lower (a class member's single declaration, a constructor, a
//!   cross-file function, a member inherited through `extends`, an interface
//!   default implementation), so for those shapes the names come from the
//!   callee's own declaration ([`declaration`]) — still a read, never a second
//!   inference, and only when exactly one arity-compatible declaration exists.
//!
//! The protocol layer projects the answers; this module never names
//! `lsp_types`.
//!
//! # Fail closed
//!
//! A wrong hint is more dangerous than a missing one, so every rule below is a
//! **proof** obligation:
//!
//! * type hints need a binding with no annotation, an initializer, a query
//!   answer that is not a recovery sentinel, and an answer whose range **is**
//!   the binding's own pattern (a fallback node would display another
//!   expression's type);
//! * parameter hints need a callee whose shared answer selected exactly one
//!   candidate (an `ambiguous`/`no-match`/`unknown` group answers nothing) — or,
//!   for a constructor or a member call only, exactly one arity-compatible
//!   declaration the callee's own form proves (the constructed class, the
//!   nominal receiver's declaration) — a declared parameter name at that
//!   position, and no spread argument there. A plain-name call with no
//!   selection proves nothing: the name is a lexical binding that may be a
//!   parameter, a local or a field, so reading a same-named module function
//!   would publish another binding's names. A position that no source can name
//!   stays silent rather than having one guessed;
//! * an argument spelled exactly like its parameter, a rest mapping and a bound
//!   exceeded all stay silent. An ordinary single-parameter call is **not**
//!   suppressed: its name is as useful as any other. What the issue calls
//!   `setter-like` is the redundant/repeated case, not every unary call.
//!
//! # Bounds and the truncation contract
//!
//! [`MAX_HINTS`] caps one request's answer, [`MAX_TYPE_LABEL_CHARS`] caps one
//! type label and [`MAX_PARAMETER_NAME_CHARS`] one parameter label. A type
//! whose rendering exceeds its bound — or that the renderer itself truncated
//! (`…` in the display) — is **omitted**, because a cut type is a guess; a hint
//! beyond the count bound is **dropped** and [`Hints::truncated`] records that
//! the answer is a prefix in source order. Both are observable here and pinned
//! by tests, and the fact travels out through the protocol answer
//! (`features::inlay_hints::InlayHintAnswer`), whose session turns it into one
//! bounded log message: `InlayHint[]` has no incomplete flag, so the client
//! would otherwise read a capped answer as a complete one.
//!
//! # Cancellation
//!
//! A cancelled request publishes **nothing**: a prefix of the hints would be a
//! wrong answer, not a short one, so cancellation clears the collection instead
//! of returning what was collected.

mod declaration;

use std::cell::OnceCell;
use std::sync::Arc;

use crate::analysis::body::{Body, BodySourceMap, Declarator, Expr, ExprId, Pat};
use crate::analysis::infer::{self, TypeAt, TypeParamAt, TypeSignatureAt};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::NominalDeclaration;
use crate::base_db::FileId;
use crate::text::{TextPosition, TextRange};

/// The most hints one request answers.
///
/// The client asks for a visible range; a file with more candidates than this in
/// one viewport is not a shape the editor renders usefully, and the bound is
/// what keeps one request's inference work finite.
pub const MAX_HINTS: usize = 128;

/// The longest **type display** this module publishes, in characters.
///
/// The label the protocol layer renders is `": " + display`, so its total
/// length can be two characters more; the bound is on the type the shared
/// renderer produced. A longer display is omitted rather than truncated: the
/// answer would otherwise name a type the source does not declare.
pub const MAX_TYPE_DISPLAY_CHARS: usize = 60;

/// The longest declared parameter name this module publishes.
pub const MAX_PARAMETER_NAME_CHARS: usize = 40;

/// The two hint families this server publishes.
///
/// The derived order is the answer's tie-breaker for two hints at one anchor;
/// it is declaration order, so a type hint sorts before a parameter hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HintKind {
    /// A local binding's inferred type, rendered as `: <type>`.
    Type,
    /// A call argument's declared parameter name, rendered as `<name>:`.
    Parameter,
}

/// One hint in the crate's own coordinates.
///
/// `anchor` is the **insertion point**: the byte position the label is drawn
/// at. The document's line index is the protocol layer's to apply, so this value
/// carries no line/character pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub anchor: TextPosition,
    pub kind: HintKind,
    /// The rendered label (`: number`, `value:`).
    pub label: String,
    /// Late-bound content `inlayHint/resolve` may attach: the selected
    /// declaration's own signature header, when the shared answer or the
    /// declaration fallback proved one. The initial answer stays lightweight —
    /// it carries no tooltip — and the resolve recomputes this fact for the
    /// hint it validates.
    pub detail: Option<String>,
}

/// One request's hint answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hints {
    /// The hints, sorted by `(anchor, kind)`.
    pub hints: Vec<Hint>,
    /// The scan stopped at [`MAX_HINTS`]: `hints` is the source-order prefix,
    /// and further candidates exist.
    pub truncated: bool,
}

/// Every hint whose insertion point lies in the half-open byte `range`.
///
/// Only bodies whose span intersects `range` are scanned, which is the issue's
/// "traverse only the intersecting Body" rule: an inference query runs only for
/// a candidate inside the window.
pub fn hints_in_range(snapshot: &AnalysisSnapshot, file: FileId, range: TextRange) -> Hints {
    scan(snapshot, file, Window::Range(range))
}

/// The one `kind` hint anchored exactly at `anchor`, for `inlayHint/resolve`.
///
/// The point query is the range scan restricted to one insertion point; it
/// answers only when the current text still produces that hint, so a stale
/// `data` value can never be answered with a different fact. The kind is a
/// filter rather than a first-match: two families may legitimately anchor at
/// one position (a declarator whose name ends where an argument starts), and a
/// resolve must find its own family instead of the other one.
pub fn hint_at(
    snapshot: &AnalysisSnapshot,
    file: FileId,
    anchor: TextPosition,
    kind: HintKind,
) -> Option<Hint> {
    scan(snapshot, file, Window::Point(anchor))
        .hints
        .into_iter()
        .find(|hint| hint.kind == kind)
}

/// What the scan is looking for: a request range or one resolve anchor.
#[derive(Debug, Clone, Copy)]
enum Window {
    Range(TextRange),
    Point(TextPosition),
}

impl Window {
    /// Whether a hint anchored at `at` belongs to this window.
    ///
    /// `Range` is half-open: a hint exactly at `end` is outside, which is the
    /// LSP range rule the client already applies to the document text.
    fn contains(self, at: TextPosition) -> bool {
        match self {
            Window::Range(range) => range.start() <= at && at < range.end(),
            Window::Point(point) => at == point,
        }
    }

    /// Whether a body's span can hold a hint of this window.
    fn intersects(self, span: TextRange) -> bool {
        match self {
            Window::Range(range) => range.start() < span.end() && span.start() < range.end(),
            Window::Point(point) => span.start() <= point && point < span.end(),
        }
    }
}

/// How one body's scan ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Cancelled,
    /// The count bound was reached; `Hints::truncated` records the truth.
    Full,
}

/// Collect the hints `window` names from every intersecting body of `file`.
fn scan(snapshot: &AnalysisSnapshot, file: FileId, window: Window) -> Hints {
    let mut out = Hints::default();
    if snapshot.cancelled() {
        return out;
    }
    let Some(parsed) = snapshot.parse_id(file) else {
        return out;
    };
    let Some(text) = snapshot.text(file) else {
        return out;
    };
    let map = snapshot.body_map_of(&parsed);
    // The declaration fallback (a call whose shared answer has no parameter
    // names) reads the callee's declaration through the module graph. Both the
    // graph and the queried module are built on demand: a file whose calls all
    // carry names pays neither.
    let graph = ModuleGraph::new(snapshot);
    let module = OnceCell::new();
    for index in 0..map.def_count() {
        if snapshot.cancelled() {
            return Hints::default();
        }
        let Some(def) = map.def_at(index) else {
            continue;
        };
        if !window.intersects(def.span) {
            continue;
        }
        let mut scan = BodyScan {
            snapshot,
            file,
            body: &def.body,
            source_map: &def.source_map,
            text: &text,
            graph: &graph,
            module: &module,
            window,
            out: &mut out,
        };
        match scan.run() {
            Flow::Continue => {}
            Flow::Cancelled => return Hints::default(),
            Flow::Full => break,
        }
    }
    out.hints.sort_by(|left, right| {
        (left.anchor, left.kind)
            .cmp(&(right.anchor, right.kind))
            .then_with(|| left.label.cmp(&right.label))
    });
    out.hints
        .dedup_by(|left, right| left.anchor == right.anchor && left.kind == right.kind);
    out
}

/// The per-body scan: the frozen inputs one body needs plus the request's
/// window and answer.
struct BodyScan<'a, 'b> {
    snapshot: &'a AnalysisSnapshot,
    file: FileId,
    body: &'a Body,
    source_map: &'a BodySourceMap,
    text: &'a str,
    /// The request's module graph: read only for the declaration fallback.
    graph: &'a ModuleGraph<'a>,
    /// The queried file's loaded module, read once per request on the first
    /// declaration fallback. Its import bindings are how a cross-file callee's
    /// declaration is found.
    module: &'a OnceCell<Option<Arc<LoadedModule>>>,
    window: Window,
    out: &'b mut Hints,
}

impl BodyScan<'_, '_> {
    /// Scan one body: its own declarator (a top-level declarator body is the
    /// initializer, not a `Decl` expression) and every declaration and call in
    /// its expression arena.
    fn run(&mut self) -> Flow {
        if let Some(declarator) = &self.body.declarator {
            let flow = self.declarator(declarator);
            if flow != Flow::Continue {
                return flow;
            }
        }
        for expression in &self.body.exprs {
            if self.snapshot.cancelled() {
                return Flow::Cancelled;
            }
            let flow = match expression {
                Expr::Decl { declarators, .. } => {
                    let mut flow = Flow::Continue;
                    for declarator in declarators {
                        flow = self.declarator(declarator);
                        if flow != Flow::Continue {
                            break;
                        }
                    }
                    flow
                }
                Expr::Call { callee, args, .. } => self.call(*callee, args, false),
                Expr::New { callee, args, .. } => self.call(*callee, args, true),
                _ => Flow::Continue,
            };
            if flow != Flow::Continue {
                return flow;
            }
        }
        Flow::Continue
    }

    /// The type hint for one declarator, when the shared model proves it.
    ///
    /// A declared annotation, a missing initializer, a destructuring pattern
    /// and a query answer that is not the binding's own pattern all answer
    /// nothing.
    fn declarator(&mut self, declarator: &Declarator) -> Flow {
        if declarator.type_ref.is_some() || declarator.initializer.is_none() {
            return Flow::Continue;
        }
        let Some(Pat::Bind {
            name: Some(_),
            ty: None,
            ..
        }) = self.body.patterns.get(declarator.pattern.index())
        else {
            return Flow::Continue;
        };
        let Some(range) = self.source_map.pat_range(declarator.pattern) else {
            return Flow::Continue;
        };
        if range.start() == range.end() {
            return Flow::Continue;
        }
        let anchor = range.end();
        if !self.window.contains(anchor) {
            return Flow::Continue;
        }
        let Some(at) =
            infer::expr_type_in_file_with_module_body(self.snapshot, self.file, range.start())
        else {
            return Flow::Continue;
        };
        if at.is_recovery || at.range != range {
            return Flow::Continue;
        }
        let Some(label) = type_label(&at) else {
            return Flow::Continue;
        };
        if push(
            self.out,
            Hint {
                anchor,
                kind: HintKind::Type,
                label,
                detail: None,
            },
        ) {
            Flow::Continue
        } else {
            Flow::Full
        }
    }

    /// The parameter-name hints for one call or `new` expression.
    ///
    /// Two sources answer, in this order: the shared inference answer (its
    /// selected candidate's declared names), and — when that answer renders a
    /// parameter without a name, or a `new` has no signature at all — the
    /// callee's own declaration through [`declaration`]. The second is a read
    /// of the declaration the call named, not a second inference; it answers
    /// only for exactly one arity-compatible declaration.
    fn call(&mut self, callee: ExprId, args: &[ExprId], is_new: bool) -> Flow {
        if args.is_empty() {
            return Flow::Continue;
        }
        let Some(callee_expression) = self.body.exprs.get(callee.index()) else {
            return Flow::Continue;
        };
        let Some(callee_range) = self.source_map.expr_range(callee) else {
            return Flow::Continue;
        };
        let Some(queried_at) = callee_query_position(callee_expression, callee_range) else {
            return Flow::Continue;
        };
        // The shared query runs one inference pass; ask it only when an
        // argument's insertion point is actually inside the window.
        let anchored = args.iter().any(|arg| {
            self.source_map
                .expr_range(*arg)
                .is_some_and(|range| self.window.contains(range.start()))
        });
        if !anchored {
            return Flow::Continue;
        }
        let Some(at) =
            infer::expr_type_in_file_with_module_body(self.snapshot, self.file, queried_at)
        else {
            return Flow::Continue;
        };
        let selected = if at.is_recovery {
            None
        } else {
            selected_signature(&at)
        };
        // The declaration fallback is only asked when the shared answer cannot
        // name an argument itself: a single signature whose names the type core
        // erased (a class member's, a cross-file function's), or a single
        // constructor, for which the shared answer has no signature at all.
        let unnamed = selected.is_some_and(|signature| {
            signature
                .params
                .iter()
                .any(|parameter| !parameter.rest && parameter_name(parameter).is_none())
        });
        // A constructor has no single signature in the shared answer (a unique
        // constructor records none at all), and an inherited or
        // interface-default member's answer can come back as a recovery. Those
        // shapes still name a declaration the call's own form proves — the
        // constructed class, the nominal receiver — so the fallback is asked
        // when the answer carries no candidate at all. It is still not taken
        // when the answer *has* an overload group and refused to select one:
        // an ambiguous group must stay silent. A plain-name call proves no
        // such declaration: the name may be a parameter, local or field
        // shadowing a same-named module function, so its recovery stays
        // silent.
        let unanswered = at.overloads.is_none()
            && selected.is_none()
            && match callee_expression {
                Expr::Name(_) => is_new,
                Expr::Member { name: Some(_), .. } => !is_new,
                _ => false,
            };
        let wanted = unnamed || unanswered;
        let arity = selected.map_or(args.len(), |signature| signature.params.len());
        let declared = if wanted {
            self.declared_call(callee_expression, is_new, arity)
        } else {
            None
        };
        if selected.is_none() && declared.is_none() {
            return Flow::Continue;
        }
        let detail = selected
            .and_then(|signature| signature.label.clone())
            .or_else(|| {
                declared
                    .as_ref()
                    .and_then(|declared| declared.detail.clone())
            });
        for (index, arg) in args.iter().enumerate() {
            if self.snapshot.cancelled() {
                return Flow::Cancelled;
            }
            let inferred = selected.and_then(|signature| signature.params.get(index));
            // The tail of a rest parameter's arguments does not map to one
            // declared name, so it is not published.
            let rest = inferred.is_some_and(|parameter| parameter.rest)
                || declared
                    .as_ref()
                    .and_then(|declared| declared.rest.get(index))
                    .copied()
                    .unwrap_or(false);
            if rest {
                continue;
            }
            let name = inferred.and_then(parameter_name).or_else(|| {
                declared
                    .as_ref()
                    .and_then(|declared| declared.names.get(index))
                    .and_then(|name| name.as_deref())
            });
            let Some(name) = name else {
                continue;
            };
            if name.chars().count() > MAX_PARAMETER_NAME_CHARS {
                continue;
            }
            let Some(arg_range) = self.source_map.expr_range(*arg) else {
                continue;
            };
            if arg_range.start() == arg_range.end() || !self.window.contains(arg_range.start()) {
                continue;
            }
            // A spread argument's mapping to the parameter is the spread's own,
            // not this position's.
            if matches!(self.body.exprs.get(arg.index()), Some(Expr::Spread(_))) {
                continue;
            }
            let argument_text = self
                .text
                .get(usize::from(arg_range.start())..usize::from(arg_range.end()))
                .map(str::trim)
                .unwrap_or_default();
            // The argument already spells the parameter name: the hint would
            // repeat the source.
            if argument_text == name {
                continue;
            }
            if !push(
                self.out,
                Hint {
                    anchor: arg_range.start(),
                    kind: HintKind::Parameter,
                    label: format!("{name}:"),
                    detail: detail.clone(),
                },
            ) {
                return Flow::Full;
            }
        }
        Flow::Continue
    }

    /// The callee declaration's parameter facts, when the declaration fallback
    /// applies.
    fn declared_call(
        &self,
        callee: &Expr,
        is_new: bool,
        arity: usize,
    ) -> Option<declaration::DeclaredParameters> {
        match callee {
            Expr::Name(name) => {
                let module = self.queried_module()?;
                declaration::declared_parameters(
                    self.snapshot,
                    self.graph,
                    module,
                    name,
                    is_new,
                    arity,
                )
            }
            Expr::Member {
                object,
                name: Some(member),
                ..
            } if !is_new => {
                let declaration = self.receiver_declaration(object)?;
                declaration::member_parameters(
                    self.snapshot,
                    self.graph,
                    &declaration,
                    member,
                    arity,
                )
            }
            _ => None,
        }
    }

    /// The queried file's module, loaded once per request when a declaration
    /// fallback first needs it.
    fn queried_module(&self) -> Option<&Arc<LoadedModule>> {
        self.module
            .get_or_init(|| {
                self.snapshot
                    .path(self.file)
                    .and_then(|path| self.graph.load(&path))
            })
            .as_ref()
    }

    /// The one declaration the receiver's inferred type names, when the shared
    /// nominal projection proves exactly one.
    ///
    /// A union, a structural type, a type parameter or a recovery sentinel
    /// names no single class whose member list could be read, so the caller
    /// stays silent. The identity (path + name token) is what makes the member
    /// lookup exact even when another class shares the type's display name.
    fn receiver_declaration(&self, object: &ExprId) -> Option<NominalDeclaration> {
        let range = self.source_map.expr_range(*object)?;
        let end = u32::from(range.end()).checked_sub(1)?;
        match infer::nominal_in_file_with_module_body(
            self.snapshot,
            self.file,
            TextPosition::new(end),
        )? {
            infer::NominalAt::Declarations(declarations) => {
                let mut declarations = declarations.into_iter();
                let only = declarations.next()?;
                declarations.next().is_none().then_some(only)
            }
            infer::NominalAt::NotNominal | infer::NominalAt::Incomplete => None,
        }
    }
}

/// `: <display>` for `at`, or `None` when the label cannot name the type.
fn type_label(at: &TypeAt) -> Option<String> {
    if at.display.contains('…') || at.display.chars().count() > MAX_TYPE_DISPLAY_CHARS {
        return None;
    }
    Some(format!(": {}", at.display))
}

/// The candidate the shared query selected for the call at `at`.
///
/// An overload group answers only through its recorded selection: `selected` is
/// `None` for every fail-closed outcome (`ambiguous`, `no-match`,
/// `unsupported-shape`, `budget-exhausted`), and publishing any candidate's
/// names then would be a guess.
fn selected_signature(at: &TypeAt) -> Option<&TypeSignatureAt> {
    match &at.overloads {
        Some(overloads) => overloads
            .selected
            .and_then(|selected| overloads.signatures.get(selected)),
        None => at.signature.as_ref(),
    }
}

/// The declared name of one parameter of a selected candidate.
///
/// The shared answer carries the name directly for a declaration this file
/// lowered ([`TypeParamAt::name`]); a nominal candidate's parameters are
/// rendered declaration text instead ([`TypeParamAt::declared`]), so the name is
/// its leading plain identifier — `value: number`, `a?: string` and
/// `a = 1` all name `a`, while a destructuring pattern or a rest marker names
/// nothing and stays silent. Nothing is inferred here: the text is the
/// declaration's own, only read.
fn parameter_name(parameter: &TypeParamAt) -> Option<&str> {
    if let Some(name) = parameter.name.as_deref() {
        return (!name.is_empty()).then_some(name);
    }
    let declared = parameter.declared.as_deref()?;
    let end = declared.find([':', '?', '=', ' ', '\t'])?;
    let name = &declared[..end];
    let mut characters = name.chars();
    let first = characters.next()?;
    let valid = (first.is_alphabetic() || first == '_' || first == '$')
        && characters
            .all(|character| character.is_alphanumeric() || character == '_' || character == '$');
    valid.then_some(name)
}

/// The byte position the shared query answers the callee's type at.
///
/// A member callee is queried at its separator (`.`) so the innermost lowered
/// node is the member access the receiver's type is looked up through — the
/// same position signature help queries. Every other callee is queried at its
/// own start.
fn callee_query_position(callee: &Expr, range: TextRange) -> Option<TextPosition> {
    match callee {
        Expr::Member {
            name: Some(name), ..
        } => {
            let end = u32::from(range.end());
            let dot = end.checked_sub(u32::try_from(name.len()).ok()?.saturating_add(1))?;
            (dot >= u32::from(range.start())).then(|| TextPosition::new(dot))
        }
        _ => Some(range.start()),
    }
}

/// Record `hint` unless the request already holds [`MAX_HINTS`].
///
/// `false` means the bound was reached and this qualifying hint was dropped;
/// the caller records the truncation truth by returning [`Flow::Full`].
fn push(out: &mut Hints, hint: Hint) -> bool {
    if out.hints.len() >= MAX_HINTS {
        out.truncated = true;
        return false;
    }
    out.hints.push(hint);
    true
}
