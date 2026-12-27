//! Request dispatch and the message loop (design §14).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::outgoing::{Connection, Sender};
use crossbeam_channel::RecvTimeoutError;
use lsp_server::{ErrorCode, Message, Request, RequestId, Response};

use crate::analysis::check::CheckProfile;
use crate::analysis::dependencies::DependencyVerdict;
use crate::analysis::host::BuildPublication;
use crate::analysis::host::{
    AnalysisHost, CloseOutcome, GenerationPublishError, ProjectBuildStep, PublicationState,
    SaveOutcome, WatchedChange,
};
use crate::analysis::loader::{LoadReport, ProjectLoad};
use crate::analysis::snapshot::{AnalysisSnapshot, InputCompleteness};
use crate::base_db::{InputError, LoaderIo, MAX_INPUT_FILE_BYTES, within_input_limit};
// `RequestContext` is this module's own dispatcher state, so the feature layer's
// request context — the one the rename gate takes — is named apart.
use crate::config::{DiscoveryPreferences, ServerConfig};
use crate::config_lang::SchemaMirror;
use crate::features::diagnostics::WorkspaceCompleteness;
use crate::features::request::RequestContext as PublishedContext;
use crate::features::routing;
use crate::metrics::contract::WorkspaceDiagnosticReading;
use crate::project::model::ProjectModel;
#[cfg(test)]
use crate::project::scope::resolve_scope;
use crate::project::scope::{
    ProjectScope, ScopeReport, WorkspaceSource, normalize_roots, resolve_workspace_scope,
};
use crate::text::document::Document;
use crate::text::edit::{ClampedPosition, EditError};
use crate::text::uri_to_path;

#[path = "private_inputs.rs"]
mod private_inputs;
#[path = "project_io.rs"]
mod project_io;
#[path = "workspace.rs"]
mod workspace;

use super::MonotonicClock;
use super::capabilities;
use super::commands;
use super::lifecycle::{
    Cancellation, PendingRequest, cancelled_id, error_response, is_exit, is_shutdown,
};
use super::pool::{JobClass, TaskPool};
use super::refresh::{DiagnosticRefresh, DiagnosticsPull, RefreshSettled, RefreshSource};
use super::semantic_tokens::SemanticTokensCache;
#[cfg(test)]
use super::trace_policy::{LOG_MESSAGE_METHOD, TRACE_CHARACTER_LIMIT};
use super::trace_policy::{TraceLevel, TracePolicy, bounded as bounded_trace_text};
use super::watcher::{
    WatchBatcher, WatchFlush, WatchFlushTrigger, WatchOutcome, WatchPolicy, WatchTick,
    WatcherRegistration,
};
use crate::analysis::build::{BackgroundBuild, BuildFailure, BuildKind, BuildSettlement};
// The injected-failure seam the state owner's panic boundary is tested through.
// It exists only in this crate's test build (design §8.4): a production server
// must not carry a message whose only purpose is to panic.
#[cfg(test)]
pub(super) use super::fault;

/// Per-message context handed to a capability handler. `state` is `&mut`
/// because a handler may have the host prepare a snapshot before the answer
/// (`R2-RENAME-INDEX-FIRST`); the message loop is single-threaded, so a handler
/// that does not use it pays nothing.
struct RequestContext<'a> {
    connection: &'a Connection,
    state: &'a mut ServerState,
    cancels: &'a Cancellation,
    pool: &'a TaskPool,
    /// The in-flight request's cancellation entry and the answer ownership this
    /// handler has or has not taken (see [`AnswerClaim`]). It lives here rather
    /// than in a handler parameter because the context is already what every
    /// handler receives: the ownership is a fact about the request being
    /// dispatched, not about any one capability's shape.
    ///
    /// `None` only for the rest of a dispatch whose handler **deferred** the
    /// request: the claim moved into the deferred queue together
    /// with the message, and the loop re-dispatches both when the generation the
    /// request waits for is published.
    claim: &'a mut Option<AnswerClaim>,
}

/// One served capability: an LSP request method bound to its params type and
/// a pure compute function `(snapshot, params) -> result`. All dispatch
/// boilerplate (params extraction, cancellation, the task pool, the
/// stale-snapshot guard, response wrapping) lives once in the implementations;
/// a new capability is one table entry plus its compute function.
trait RequestHandler {
    /// The LSP method name served by this handler.
    fn method(&self) -> &'static str;

    /// The document URI this request is scoped to, when it is a
    /// document-scoped request (the desynchronised-request gate in
    /// [`handle_message`] reads it).
    ///
    /// Read from the **raw params** rather than the typed ones because the gate
    /// runs before the handler extracts them, and every document-scoped LSP
    /// params object spells the field `textDocument.uri` on the wire (the Rust
    /// fields are `text_document`/`uri`, but serde renames the protocol field
    /// to camelCase: `DocumentDiagnosticParams`, `GotoDefinitionParams`,
    /// `HoverParams`, `CompletionParams`, `DocumentSymbolParams`,
    /// `RenameParams`, …). A method whose params name no document —
    /// `workspace/diagnostic`, `completionItem/resolve` — answers `None` and is
    /// never gated. Reading the pointer avoids deserialising a large
    /// non-document params value (`CompletionItem`) just to find nothing.
    fn document_uri(&self, request: &Request) -> Option<String> {
        request
            .params
            .pointer("/textDocument/uri")
            .or_else(|| request.params.pointer("/data/uri"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    /// Answer `request`; returns `true` when the message loop should exit.
    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool>;
}

impl RequestContext<'_> {
    /// The claim the loop registered for this request.
    ///
    /// Every dispatched request has one until a handler defers it; the
    /// `expect` is the loop's own invariant, not a possibility.
    fn registered_claim(&mut self) -> &mut AnswerClaim {
        registered_claim(self.claim)
    }

    /// Send the answer the **session** produces for this request and close the
    /// entry its claim registered — see [`answer_for_session`].
    fn answer_for_session(
        &mut self,
        response: impl FnOnce(&RequestId) -> Response,
    ) -> anyhow::Result<()> {
        answer_for_session(self.connection, self.registered_claim(), response)
    }

    /// Park this request until the generation it needs is published
    ///
    /// The message is re-dispatched — with its claim, so the answer is still
    /// owed exactly once and the request id stays cancellable — when a build
    /// settles; the capability then re-evaluates its own gate over the published
    /// generation. Nothing here answers, and nothing here blocks: the request
    /// simply stops being this turn's work.
    fn defer_request(&mut self, message: Message, kind: PreparationWait) {
        let claim = self
            .claim
            .take()
            .expect("a deferred request still owns the answer the loop registered");
        self.state.defer_request(message, claim, kind);
    }

    /// The stage observer for one pooled request, or `None` when the session
    /// records no stage trace (`--no-lsp-trace`, in-memory test). Debug builds
    /// only, like the recorder itself.
    ///
    /// The revision is read at the moment the observer is built — which is the
    /// moment the request's snapshot was captured — so every stage record of
    /// one request carries the same revision the answer keys on, and a stale
    /// move of the counter after this point is visible as a *new* observer on
    /// the next request rather than a silent edit of this one. Queue depth is
    /// not frozen: the observer reads the live pool gauge at each observation,
    /// which is what makes `start` with depth 3 mean "three jobs were still
    /// unfinished when this one began — this job counted, the others queued or
    /// running" (the pool gauge brackets a job from accept to finish; issue
    /// finding D2).
    #[cfg(debug_assertions)]
    fn stage_observer(
        &self,
        method: &'static str,
        id: &RequestId,
        class: JobClass,
        gate: &'static str,
    ) -> Option<StageObserver> {
        self.state.stage_tap.as_ref().map(|tap| StageObserver {
            tap: tap.clone(),
            gate,
            class: class.as_str(),
            temperature: if self.state.project.host.build_in_flight()
                || !self.state.project.host.project_inputs_complete()
            {
                "cold"
            } else {
                "hot"
            },
            request: crate::trace::record::id_value(id),
            method,
            revision: self.state.project.current_revision.load(Ordering::SeqCst),
            pending: self.pool.pending_counter(),
        })
    }
}

/// One pooled request's stage observations for the JSONL trace.
///
/// Cheap to clone and `Send + 'static`, so the state-owner half (prepare,
/// enqueued) and the worker half (start, compute_end) of one request share the
/// same correlation fields without the worker needing the dispatch context.
#[cfg(debug_assertions)]
#[derive(Clone)]
struct StageObserver {
    tap: crate::trace::Tap,
    /// The capability's cold-gate class for this request: `local`,
    /// `static-specifier` or `project`. Every stage record of the
    /// request carries it, so a trace can split preparation time by what the
    /// request proved it needed. `pooled` is the value for capabilities whose
    /// table entry has no gate.
    gate: &'static str,
    /// `interactive` or `background`: which queue this request belongs to.
    class: &'static str,
    /// `cold` when the state owner still owed project preparation when this
    /// request entered, `hot` otherwise.
    temperature: &'static str,
    /// The request id in its wire spelling, identical to the id the transport's
    /// receive/write records carry — which is what lets a report reassemble
    /// receive→prepare→enqueue→start→compute end→write for one request.
    request: serde_json::Value,
    method: &'static str,
    revision: u64,
    pending: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(debug_assertions)]
impl StageObserver {
    /// Record one stage of this request. `stage` is from the closed set
    /// `prepare` | `enqueued` | `start` | `compute_end` | `serialize_start` |
    /// `serialize_end`.
    /// The thread-local context the parse cache reads when it waits on a lock
    /// during this request's compute.
    fn lock_wait_scope(&self) -> crate::trace::LockWaitScope {
        crate::trace::LockWaitScope {
            tap: self.tap.clone(),
            request: self.request.clone(),
            method: self.method,
            revision: self.revision,
            queue_depth: self.pending.load(Ordering::Acquire),
            class: self.class,
            temperature: self.temperature,
            gate: Some(self.gate),
        }
    }

    fn observe(&self, stage: &str) {
        self.tap.record(crate::trace::record::stage_with_context(
            stage,
            &self.request,
            &crate::trace::record::StageContext {
                method: self.method,
                revision: self.revision,
                queue_depth: self.pending.load(Ordering::Acquire),
                class: Some(self.class),
                temperature: Some(self.temperature),
                gate: Some(self.gate),
            },
        ));
    }
}

/// A capability computed on the task pool with cancellation checks and the
/// stale-snapshot guard around the pure compute function.
///
/// `compute` is a shared closure rather than a bare `fn` for the same reason
/// [`PooledPrepared`]'s is: one capability's **answer set** depends on a fact
/// the session fixed at `initialize` — `textDocument/diagnostic` runs the full
/// check pipeline for a session serving a project and the syntax-only profile
/// for a detached one — so its table entry captures that profile
/// instead of the profile being reconstructed per request.
struct Pooled<P, R> {
    method: &'static str,
    /// Which queue this capability's requests belong to. The
    /// class is per capability, decided here where the method name is known:
    /// a navigation answer a user is waiting for is interactive, a diagnostics
    /// sweep that the editor pulls on its own schedule is background.
    class: JobClass,
    compute: PooledCompute<P, R>,
}

/// The compute of a plain pooled capability, shared with its worker.
///
/// Named for the same reason as [`PreparedCompute`], and factored into an alias
/// because `Arc<dyn Fn(&AnalysisSnapshot, &P) -> R + Send + Sync>` is the
/// capability's contract rather than an inline detail.
type PooledCompute<P, R> = Arc<dyn Fn(&AnalysisSnapshot, &P) -> R + Send + Sync>;

impl<P, R> RequestHandler for Pooled<P, R>
where
    P: serde::de::DeserializeOwned + Send + 'static,
    R: serde::Serialize + 'static,
{
    fn method(&self) -> &'static str {
        self.method
    }

    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool> {
        #[cfg(debug_assertions)]
        let request_id = request.id.clone();
        let params = match extract_params::<P>(self.method, &request) {
            Ok(extracted) => extracted,
            Err(response) => {
                ctx.answer_for_session(|_| response)?;
                return Ok(false);
            }
        };
        // The snapshot the compute answers from is captured **before** the claim
        // is taken over, so a panic here is still the session's to answer — and
        // the entry the loop registered is closed by the claim's guard.
        let snapshot = ctx
            .state
            .project
            .host
            .snapshot()
            .with_document_uri(self.document_uri(&request).as_deref());
        let current_revision = ctx.state.project.current_revision.clone();
        let cancels = ctx.cancels.clone();
        let compute = self.compute.clone();
        let sender = ctx.connection.sender.clone();
        // The generation is **derived** state, so it is read live from the host
        // here and stamped onto the snapshot the answer runs over.
        // Every other field is revision-keyed published state, and `Building`
        // deliberately moves no revision — a snapshot that came from a
        // revision-keyed cache can therefore predate the start of a build, and a
        // gate reading `Ready` from it would answer over a table the build has
        // already superseded. It is read before the claim below is taken over,
        // so the whole snapshot the worker answers from is captured while a
        // panic here is still the session's to answer.
        let snapshot = snapshot.with_load_generation(ctx.state.project.host.gate_load_generation());
        // the request's cancellation flag travels with the snapshot,
        // so the computation's own file boundaries can observe a cancellation
        // that arrives while the request is queued or running. Read before the
        // claim takes the answer over, so a panic here is still the session's.
        let cancellation = ctx.registered_claim().pending().cancellation_token();
        let snapshot = match cancellation {
            Some(token) => snapshot.with_cancellation(token),
            None => snapshot,
        };
        // the snapshot the answer will run over exists — the
        // prepare phase is over, the enqueue phase starts here.
        #[cfg(debug_assertions)]
        let observer = ctx.stage_observer(self.method, &request_id, self.class, "pooled");
        #[cfg(debug_assertions)]
        if let Some(observer) = &observer {
            observer.observe("prepare");
        }
        // From here this handler owns the answer: the entry becomes the worker's
        // before the job can be picked up, so the guard and the worker's own
        // `finish` can never both close it (`PendingRequest::schedule`).
        let job_key = ctx.registered_claim().pending().key();
        ctx.registered_claim().claim();
        let answer_id = ctx.registered_claim().pending().schedule();
        ctx.connection
            .sender
            .note_class(&answer_id, self.class.as_str());
        let job_id = answer_id.clone();
        let refusal_id = answer_id.clone();
        // a request the pool drops before a worker runs it — evicted
        // from a full queue, or drained when the session ends — still owes
        // exactly one terminal answer, and this is it. The pool calls it once,
        // and only for a job that never ran.
        let evicted_id = answer_id.clone();
        let evicted_cancels = ctx.cancels.clone();
        let evicted_sender = ctx.connection.sender.clone();
        #[cfg(debug_assertions)]
        let job_observer = observer.clone();
        let scheduled = ctx.pool.spawn_keyed(
            job_key,
            self.class,
            move || {
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("start");
                }
                // Lock waits inside this compute are recorded as their own
                // `lock_wait` stage, attributed to this request.
                #[cfg(debug_assertions)]
                let _lock_scope = job_observer
                    .as_ref()
                    .map(StageObserver::lock_wait_scope)
                    .map(crate::trace::install_lock_wait_scope);
                let response = contained_response(job_id, &cancels, || {
                    pooled_response(
                        &snapshot,
                        &current_revision,
                        &cancels,
                        answer_id,
                        params,
                        compute.as_ref(),
                    )
                });
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("compute_end");
                    // The response halves of the request path are observed as
                    // a pair too: `serialize_start`→`serialize_end` is the URI
                    // projection and the handoff to the transport, while the
                    // transport's own `send` record marks the frame written
                    observer.observe("serialize_start");
                }
                let sent = sender.send(Message::Response(response));
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("serialize_end");
                }
                let _ = sent;
            },
            move || settle_unqueued(&evicted_cancels, &evicted_sender, evicted_id),
        );
        match &scheduled {
            Ok(()) =>
            {
                #[cfg(debug_assertions)]
                if let Some(observer) = &observer {
                    observer.observe("enqueued");
                }
            }
            Err(unavailable) => {
                // The pool has no worker: nothing will ever answer this id, so the
                // entry this handler was given is closed here, exactly once.
                ctx.cancels.finish(&refusal_id);
                ctx.connection
                    .sender
                    .send(Message::Response(error_response(
                        refusal_id,
                        ErrorCode::InternalError,
                        format!("request could not be scheduled: {unavailable}"),
                    )))?;
            }
        }
        Ok(false)
    }
}

/// Why a finished answer may not be presented: the one staleness question both
/// pooled executors ask.
///
/// `None` means the answer may go out. `Some(reason)` means it must be refused
/// `ContentModified`, and the reason is the evidence a report needs to tell the
/// two refusals apart: an input the answer *read* moved, or an answer whose
/// read set cannot be proven current.
///
/// The global revision is still the first test, and it is a cheap one: an
/// unchanged revision means nothing moved at all. Only when it moved does the
/// dependency question get asked — a recorded read set that is still current
/// licenses the answer, where a revision-only rule would refuse every answer for
/// any edit anywhere in the workspace.
fn stale_reason(snapshot: &AnalysisSnapshot, current_revision: &AtomicU64) -> Option<&'static str> {
    if current_revision.load(Ordering::Acquire) == snapshot.revision {
        return None;
    }
    match snapshot.dependencies_are_fresh() {
        DependencyVerdict::Fresh => None,
        DependencyVerdict::Stale { reason } => Some(reason),
        DependencyVerdict::Unproven => {
            Some("the inputs this answer read cannot be proven unchanged")
        }
    }
}

/// Shared executor for pooled capabilities: the pre-compute cancellation
/// check, the post-compute cancellation check, the stale-snapshot guard
/// (`ContentModified`), and response wrapping.
fn pooled_response<P, R>(
    snapshot: &AnalysisSnapshot,
    current_revision: &AtomicU64,
    cancels: &Cancellation,
    id: RequestId,
    params: P,
    compute: impl Fn(&AnalysisSnapshot, &P) -> R,
) -> Response
where
    R: serde::Serialize,
{
    if cancels.is_cancelled(&id) {
        cancels.finish(&id);
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    let result = compute(snapshot, &params);
    if cancels.finish(&id) {
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if let Some(reason) = stale_reason(snapshot, current_revision) {
        return error_response(
            id,
            ErrorCode::ContentModified,
            format!("document content changed: {reason}"),
        );
    }
    response_value(id, result)
}

/// Shared executor for fallible pooled capabilities: the same cancellation
/// checks and stale-snapshot guard as [`pooled_response`], with a compute
/// rejection mapped to its LSP error response and a **commit hook** for an
/// answer that passed both guards and is being sent.
///
/// The commit runs strictly **after** the post-compute cancellation check, the
/// stale-snapshot guard and a successful serialization of the answer: a
/// cancelled, `ContentModified` or unserializable answer never reaches it. A
/// capability with no post-guard state passes a no-op commit.
fn pooled_fallible_response<P, R>(
    snapshot: &AnalysisSnapshot,
    current_revision: &AtomicU64,
    cancels: &Cancellation,
    id: RequestId,
    params: P,
    compute: impl Fn(&AnalysisSnapshot, &P) -> Result<R, RequestFailure>,
    commit: impl FnOnce(&AnalysisSnapshot, &P, &R),
) -> Response
where
    R: serde::Serialize,
{
    if cancels.is_cancelled(&id) {
        cancels.finish(&id);
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    let result = compute(snapshot, &params);
    if cancels.finish(&id) {
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if let Some(reason) = stale_reason(snapshot, current_revision) {
        return error_response(
            id,
            ErrorCode::ContentModified,
            format!("document content changed: {reason}"),
        );
    }
    match result {
        Ok(result) => match serde_json::to_value(&result) {
            Ok(value) => {
                commit(snapshot, &params, &result);
                Response::new_ok(id, value)
            }
            Err(error) => error_response(
                id,
                ErrorCode::InternalError,
                format!("failed to serialize response: {error}"),
            ),
        },
        Err(failure) => error_response(id, failure.code, failure.message),
    }
}

/// One in-flight request on the state owner: its cancellation entry, and whether
/// the answer is still the session's to give.
///
/// The loop builds one of these **before** it dispatches a request, so the
/// session owns the answer from the first byte of the message. A handler takes
/// the answer over with [`claim`](Self::claim) at the moment it can produce one
/// — a worker that will answer it, or an answer it sends itself — and says
/// nothing before that. That is what makes "is this request still unanswered?"
/// answerable *after* a panic, which is the only question the boundary has.
///
/// The cancellation entry is owned by the guard inside it and nowhere else, so
/// it is closed exactly once on every path: refused here, handed to the pool
/// with [`schedule`](Self::schedule), or by the guard's own `Drop` when the
/// handler unwound before either.
struct AnswerClaim {
    id: RequestId,
    pending: PendingRequest,
    claimed: bool,
}

impl AnswerClaim {
    /// Register `id` and take ownership of the answer.
    fn new(cancels: &Cancellation, id: &RequestId) -> AnswerClaim {
        AnswerClaim {
            id: id.clone(),
            pending: PendingRequest::start(cancels, id),
            claimed: false,
        }
    }

    /// The request this claim is for.
    fn id(&self) -> &RequestId {
        &self.id
    }

    /// Take the answer over from the session: this handler will produce one.
    fn claim(&mut self) {
        self.claimed = true;
    }

    /// Whether the answer is still the session's to give.
    fn is_unclaimed(&self) -> bool {
        !self.claimed
    }

    /// The cancellation entry, for a handler that hands it to the pool or closes
    /// it itself.
    fn pending(&mut self) -> &mut PendingRequest {
        &mut self.pending
    }

    /// The one answer a deferred request gets when the session can no longer
    /// serve it — the client cancelled it while it waited, or the session is
    /// ending. Closing the entry is part of the answer, exactly as
    /// in [`answer_panic`](Self::answer_panic): the session owned the entry and
    /// no worker is coming for it.
    fn answer_refused(&mut self, code: ErrorCode, message: &str) -> Response {
        self.pending.refuse();
        error_response(self.id.clone(), code, message)
    }

    /// The one answer a request the session still owes gets when the step that
    /// owed it panicked: the entry goes with the request, and the client is told
    /// the request failed.
    ///
    /// This is [`panic_response`] plus the entry's one removal, and it runs only
    /// while the claim is unclaimed — a handler that had already taken the
    /// answer owns the response, and the boundary must not send a second one.
    fn answer_panic(&mut self, cause: &str) -> Response {
        self.pending.refuse();
        panic_response(&self.id, cause)
    }
}

/// Containment layer 2 (design §8.4, §14.1): run one pooled request's response
/// computation, and answer the request with an internal error when it panics.
///
/// Both layers are needed. Layer 1 ([`TaskPool`]) keeps the worker — and so the
/// pool's capacity — alive for *any* job, including a job that is not a request
/// and has nobody to answer; only this layer can turn a panic into a protocol
/// response, because only here is the request id known. Without layer 1 a
/// panicking non-request job would still cost a worker; without this layer the
/// client would wait forever on a request whose worker survived it.
///
/// `AssertUnwindSafe` is asserted over the computation, not taken for granted:
/// what the computation reads is an immutable snapshot and the atomic revision
/// counter, and the only state it may write is mutex-guarded bookkeeping whose
/// accessors recover from poisoning, so a panic can cut the computation short
/// but cannot leave a value half-updated for another thread to observe.
fn contained_response(
    id: RequestId,
    cancels: &Cancellation,
    compute: impl FnOnce() -> Response,
) -> Response {
    match catch_unwind(AssertUnwindSafe(compute)) {
        Ok(response) => response,
        Err(payload) => {
            // The request is over, so the entry the worker was tracking goes
            // with it — exactly as the answered and the cancelled paths leave it.
            cancels.finish(&id);
            panic_response(&id, &panic_text(payload))
        }
    }
}

/// The one answer a request whose job the pool never ran still owes.
///
/// The job is settled by one of two distinct facts, and the client is told
/// which: a `$/cancelRequest` that arrived while it was queued is
/// `RequestCanceled` (the client asked), while a capacity eviction or session
/// drain is `ServerCancelled` (the pool dropped it). Closing the cancellation
/// entry is part of the answer, exactly as on every other terminal path.
fn settle_unqueued(cancels: &Cancellation, sender: &Sender, id: RequestId) {
    let cancelled = cancels.finish(&id);
    let (code, message) = if cancelled {
        (ErrorCode::RequestCanceled, "request cancelled")
    } else {
        (
            ErrorCode::ServerCancelled,
            "request cancelled: the request pool dropped it before a worker ran it",
        )
    };
    let _ = sender.send(Message::Response(error_response(id, code, message)));
}

/// The one client-facing answer a request whose handler panicked gets.
///
/// Shared by [`contained_response`] (a pooled compute) and the session's
/// boundary ([`state_owner_step`], through [`AnswerClaim::answer_panic`]), so
/// the wording and the code are one policy rather than two that can drift.
/// Closing the request's cancellation entry is *not* here: each path owns its
/// entry — the worker through the [`Cancellation`] it was given, the state
/// thread through the [`PendingRequest`] guard — and the owner is the only thing
/// that can close it exactly once.
///
/// `cause` is [`panic_text`]'s bounded form of the payload: what the failing code
/// passed to `panic!` or `expect`, which is what makes the answer reportable.
/// The panic's *location* is deliberately left out — it names a path inside the
/// server's own source tree, which the client has no business reading. The
/// location is not lost: the default panic hook writes the panic and its location
/// to the server's stderr before this response is built.
fn panic_response(id: &RequestId, cause: &str) -> Response {
    error_response(
        id.clone(),
        ErrorCode::InternalError,
        format!("request handler panicked: {cause}"),
    )
}

/// How much of a panic's own message one response may carry.
///
/// A payload can be built from request data (an assertion that prints two
/// documents, say), and a response is not a log sink: the client needs enough
/// to recognize and report the failure, not the whole value that failed it.
const PANIC_MESSAGE_LIMIT: usize = 200;

/// The bounded text of a panic payload, without the role prefix.
///
/// Shared by [`panic_message`] (a request handler's panic, answered to the
/// client) and the state-owner catch in [`run`] (a session-ending panic,
/// reported in the session's own error), so both name the violated condition
/// the same way and neither echoes an unbounded payload.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    let bounded: String = text.chars().take(PANIC_MESSAGE_LIMIT).collect();
    if bounded.len() == text.len() {
        bounded
    } else {
        format!("{bounded}...")
    }
}

// ---------------------------------------------------------------------------
// The state owner's panic boundary (design §8.4, §14.1).
// ---------------------------------------------------------------------------
//
// One containment, in the loop that dispatches messages, covering every message
// class — the document notifications, the requests, the coalesced watcher batch
// and an explicit project reload (`arkts/reloadProject` or
// `workspace/executeCommand`). A boundary per handler would be four places to
// keep the same policy, and a new message class would be the one place that
// forgot it.
//
// What the boundary does with a panic is **not** "resume or die", because the
// honest answer depends on a fact only the host has:
//
// * **Consistency proven.** No atomic publication transaction was in flight
//   ([`AnalysisHost::publication_state`]), so the host holds exactly what the
//   last step that returned committed. A defect in the message that failed is
//   one message's defect: the session records it, the client's own request is
//   answered (or already was, by [`contained_handoff`]), and the loop serves
//   the next one.
// * **Consistency unprovable.** A transaction began and did not return, so the
//   host may be half-written. There is no repair that does not invent state:
//   the session ends with its own error, which still lets the transport tear
//   down normally (the writer flush) instead of unwinding past it.
//
// The evidence is the transaction's commit and nothing else. A flag saying "we
// already panicked once" would be a second source of truth that can disagree
// with the transactions it is supposed to describe, and the disagreement is
// exactly the case where the next answer would come from state no client sent.

/// How many **consecutive** state-owner panics one session contains before it
/// stops containing them.
///
/// Containment is right for a single recoverable defect, and wrong as a way to
/// live: a message class that panics on every message would otherwise be
/// contained forever, and each containment costs the client a failed request
/// while the loop keeps taking more work it will also fail. The counter resets
/// the moment a step returns normally, so the budget measures a *run* of
/// failures rather than the session's lifetime, and a session that recovers
/// pays nothing.
///
/// Three, not one: one failure has plausible explanations (a single malformed
/// message, one transient state), and a run of them does not — by the fourth
/// consecutive one the defect is structural, and the loop's own evidence (the
/// trace the client already has) is worth more than another failed request.
const MAX_CONTAINED_STATE_PANICS: u32 = 3;

/// The state-owner step duration that counts as a stall.
///
/// The interactive budgets are milliseconds; a single state-owner step this
/// long is the "long computation on the interactive thread" the issue forbids,
/// so it is counted and reported rather than silently absorbed.
const STATE_OWNER_STALL_THRESHOLD: Duration = Duration::from_millis(250);

/// The state owner's record of how it is surviving panics.
///
/// Owned by the message loop, so it is the loop that decides whether the next
/// step is served — not a handler, and not a static.
#[derive(Debug, Default)]
struct StateRecovery {
    consecutive: u32,
}

impl StateRecovery {
    /// One client message was dispatched without a panic, so the session is
    /// serving again and the next failure starts its own run.
    fn served(&mut self) {
        self.consecutive = 0;
    }
}

/// What one state-owner step is for.
///
/// It exists for the budget, and only the budget: a run of containments is reset
/// by a **message** the session dispatched cleanly. The flushes the loop runs
/// beside a message — the barrier, the debounce deadline, the shutdown boundary
/// — are the loop's own bookkeeping, and a client that panics on every
/// notification gets a barrier flush between each one, so letting those reset
/// would make the budget unreachable for exactly the defect it exists to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    /// The dispatch of one client message.
    Message,
    /// A watcher flush the loop runs on its own schedule or beside a message.
    Bookkeeping,
}

/// Which kind of state-owner step a boundary is around.
///
/// The classification is what the boundary logs and what the injected-failure
/// seam keys on, so "which message classes are covered" is one function rather
/// than a property of the loop's control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MessageClass {
    /// A `Message::Request`: a capability served here or handed to the pool.
    Request,
    /// A `Message::Notification` the state owner handles itself
    /// (`didOpen`/`didChange`/`didSave`/`didClose`, `$/cancelRequest`, …).
    Notification,
    /// A `workspace/didChangeWatchedFiles` batch the policy coalesced and the
    /// loop applied. It is a separate class because it is the one message whose
    /// work the policy **queues**: a batch this step released is owned by it
    /// until the host publishes it.
    WatcherBatch,
    /// An explicit project reload: re-discovery plus a whole-project
    /// publication, through either entry point (the deprecated
    /// `arkts/reloadProject` request or `workspace/executeCommand`).
    Reload,
    /// A `Message::Response` — the dynamic watched-file registration's answer,
    /// or an answer to a server-initiated request nobody is waiting on.
    Response,
    /// The loop's own project-build tick: one bounded batch of the stepped load
    /// the session is driving. It is not a message, but it mutates
    /// the host — its terminal batch publishes the whole next generation — so it
    /// belongs to the same boundary as every other step and logs under the same
    /// vocabulary.
    ProjectBuild,
}

impl MessageClass {
    /// The name the arming request uses for this class, and the one it echoes
    /// back. One vocabulary, so a test that misspells it gets a refusal instead
    /// of a fault that quietly never fires.
    #[cfg(test)]
    fn arm_name(self) -> &'static str {
        match self {
            MessageClass::Request => "request",
            MessageClass::Notification => "notification",
            MessageClass::WatcherBatch => "watcherBatch",
            MessageClass::Reload => "reload",
            MessageClass::Response => "response",
            MessageClass::ProjectBuild => "projectBuild",
        }
    }

    /// The class an arming request named, or `None` for a name no class has.
    #[cfg(test)]
    fn from_arm_name(name: &str) -> Option<MessageClass> {
        [
            MessageClass::Request,
            MessageClass::Notification,
            MessageClass::WatcherBatch,
            MessageClass::Reload,
            MessageClass::Response,
            MessageClass::ProjectBuild,
        ]
        .into_iter()
        .find(|class| class.arm_name() == name)
    }

    /// What the boundary's trace calls this step, for a reader who has the log
    /// and not the source.
    fn subject(self) -> &'static str {
        match self {
            MessageClass::Request => "a request",
            MessageClass::Notification => "a notification",
            MessageClass::WatcherBatch => "a watched-file batch",
            MessageClass::Reload => "an explicit project reload",
            MessageClass::Response => "a client response",
            MessageClass::ProjectBuild => "a project build step",
        }
    }
}

/// Whether `request` asks for the explicit project reload, through either the
/// standard command or the deprecated request.
///
/// One predicate, because the loop classifies, traces and contains this message
/// class once: a second spelling here would let the deprecated path be treated
/// as an ordinary request.
fn is_reload_request(request: &Request) -> bool {
    request.method == RELOAD_PROJECT_METHOD
        || (request.method == commands::EXECUTE_COMMAND_METHOD
            && request
                .params
                .get("command")
                .and_then(serde_json::Value::as_str)
                == Some(commands::RELOAD_PROJECT))
}

/// The class `message` belongs to.
///
/// One place, so the loop cannot classify a message one way and the boundary
/// (or a test) another: a `workspace/didChangeWatchedFiles` notification is
/// coalesced by the loop rather than dispatched, and an explicit project reload
/// (the deprecated `arkts/reloadProject` request or `workspace/executeCommand`)
/// is a request that publishes the whole project rather than answering from a
/// snapshot — both of which are what make them their own class.
fn message_class(message: &Message) -> MessageClass {
    match message {
        Message::Notification(notification) if is_watched_files_notification(message) => {
            MessageClass::WatcherBatch
        }
        Message::Notification(_) => MessageClass::Notification,
        Message::Request(request) if is_reload_request(request) => MessageClass::Reload,
        Message::Request(_) => MessageClass::Request,
        Message::Response(_) => MessageClass::Response,
    }
}

/// Containment for one state-owner step: run it, and turn a panic into either a
/// recorded, survived failure or the session's own error — decided by the host's
/// commit record, not by a guess.
///
/// Every step the loop runs goes through here, so "a panic on the state owner
/// is contained and the session survives when — and only when — consistency is
/// provable" is one policy rather than one per handler.
///
/// On a contained panic the step's own cleanup runs first, from the unwind
/// itself: the request's cancellation entry ([`PendingRequest`]) and the
/// watcher batch the step owned ([`ServerState::requeue_in_flight_watch`]) are
/// both returned by their own guards. What is left to decide here is the
/// session's fate and the log line.
///
/// A request's answer is produced here only while the session still owes it —
/// the [`AnswerClaim`] knows whether a handler took it over — so a request whose
/// handler had already claimed it (a worker that will answer, or an answer a
/// handler sends itself) never receives a second response.
fn state_owner_step(
    connection: &Connection,
    state: &mut ServerState,
    recovery: &mut StateRecovery,
    class: MessageClass,
    kind: StepKind,
    claim: &mut Option<AnswerClaim>,
    step: impl FnOnce(&mut ServerState, &mut Option<AnswerClaim>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let state_ref = &mut *state;
    let claim_ref = &mut *claim;
    let started = std::time::Instant::now();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // The slow-fault seam (test builds only) runs inside this boundary, so
        // the production stall detector below measures a real state-owner step
        // rather than a test thread.
        #[cfg(test)]
        fault::delay(class, fault::Stage::Before);
        step(state_ref, claim_ref)
    }));
    state.record_state_owner_step(class, kind, started.elapsed());
    match outcome {
        Ok(result) => {
            if kind == StepKind::Message {
                recovery.served();
            }
            result
        }
        Err(payload) => {
            let consistency = state.project.host.publication_state();
            // Cleanup before the trace, so the log line can report what the
            // session did with the work the step owned rather than the client
            // having to infer it. Only a contained panic requeues: a boundary
            // that ends the session has no later step to apply the events, and
            // the host is dropped with the loop.
            let requeued = if consistency == PublicationState::Committed {
                state.requeue_in_flight_watch()
            } else {
                None
            };
            recovery.consecutive += 1;
            let cause = panic_text(payload);
            // The fate is decided before it is reported, so the trace can never
            // say "keeps serving" about a session that is about to end.
            let outcome = match consistency {
                PublicationState::Torn => PanicOutcome::UnprovableState,
                PublicationState::Committed
                    if recovery.consecutive > MAX_CONTAINED_STATE_PANICS =>
                {
                    PanicOutcome::BudgetExhausted
                }
                PublicationState::Committed => PanicOutcome::Contained,
            };
            trace(
                &state.trace,
                contained_trace(class, outcome, recovery.consecutive, requeued),
            );
            answer_unclaimed_request(connection, claim, &cause);
            match outcome {
                PanicOutcome::Contained => Ok(()),
                // The host is provably consistent again, but this session has
                // stopped treating a run of failures as one recoverable defect.
                PanicOutcome::BudgetExhausted => Err(anyhow::anyhow!(
                    "{} consecutive state-owner panics were contained, so this session stops \
                     containing them; the last one handled {}: {cause}",
                    recovery.consecutive,
                    class.subject()
                )),
                // The host may be half-written, and nothing here can repair it
                // without inventing state. The session ends with its own error,
                // which is also what lets the transport tear down normally rather
                // than being skipped by an unwind.
                PanicOutcome::UnprovableState => Err(anyhow::anyhow!(
                    "the state owner panicked while a publication transaction was in flight, so \
                     the host may be inconsistent and the session cannot continue; the step was \
                     {}: {cause}",
                    class.subject()
                )),
            }
        }
    }
}

/// What the boundary decided about one caught panic — decided **before** it is
/// reported, so the client is never told "keeps serving" about a session that is
/// about to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanicOutcome {
    /// Consistency is proven and the budget has room: the session serves on.
    Contained,
    /// Consistency is proven, but this session has contained as many
    /// consecutive panics as it will.
    BudgetExhausted,
    /// A publication transaction did not commit: nothing can prove the host is
    /// consistent, so the session ends.
    UnprovableState,
}

/// Answer the request the session still owes, if the step that owed it panicked
/// before any handler took the answer over.
///
/// One send, and never two: the [`AnswerClaim`] records the hand-off, so a
/// request a worker was already given — or one a handler answered itself — is
/// left alone. A closed channel is not worth failing anything over: the client is
/// gone, and the session is about to observe the same thing.
/// The claim the loop registered for a dispatched request.
///
/// Every request the loop dispatches has one until a handler defers it; the
/// `expect` is that invariant, not a possibility.
fn registered_claim(claim: &mut Option<AnswerClaim>) -> &mut AnswerClaim {
    claim
        .as_mut()
        .expect("the loop registers a claim for every request it dispatches")
}

fn answer_unclaimed_request(connection: &Connection, claim: &mut Option<AnswerClaim>, cause: &str) {
    let Some(claim) = claim.as_mut() else {
        return;
    };
    if !claim.is_unclaimed() {
        return;
    }
    let response = claim.answer_panic(cause);
    let _ = connection.sender.send(Message::Response(response));
}

/// Answer a request the loop refuses before any handler runs, and close the entry
/// its claim registered.
///
/// The refusals that live in `handle_message`'s own prologue — invalid params, an
/// unknown method, a desynchronised document — and the answer a contained panic
/// gives the request the session still owes are all one shape: the **session**
/// answers, so it takes the claim over and closes the entry. Nothing else will:
/// there is no worker coming, and a cancellation arriving for this id afterwards
/// must find nothing (see [`Cancellation`]).
fn answer_for_session(
    connection: &Connection,
    claim: &mut AnswerClaim,
    response: impl FnOnce(&RequestId) -> Response,
) -> anyhow::Result<()> {
    let response = response(claim.id());
    claim.claim();
    claim.pending().refuse();
    connection.sender.send(Message::Response(response))?;
    Ok(())
}

/// The one trace a contained state-owner panic produces.
///
/// It names the facts a reader of the log needs: which kind of step failed,
/// whether the session is serving on, and what happened to the work it owned.
/// The panic payload itself is **not** copied into the trace: a payload can be
/// built from client-derived text or from server source locations, and the
/// client trace must not carry a path the client does not hold. The default
/// panic hook has already written the payload and location to the server's
/// stderr, which is the operator's channel; this line says so. Its **count** is
/// bounded too: the run of containments is over at
/// [`MAX_CONTAINED_STATE_PANICS`], after which the session ends instead of
/// logging again. A message class that panics on every message therefore cannot
/// turn the client's log into the unbounded thing it would be with one line per
/// attempt.
fn contained_trace(
    class: MessageClass,
    outcome: PanicOutcome,
    run: u32,
    requeued: Option<(usize, usize)>,
) -> String {
    let recovery = match outcome {
        PanicOutcome::Contained => format!(
            "the analysis host committed every transaction it started, so the state is \
             consistent and the session keeps serving (consecutive contained panic {run} of \
             {MAX_CONTAINED_STATE_PANICS})"
        ),
        PanicOutcome::BudgetExhausted => format!(
            "the analysis host committed every transaction it started, so the state is \
             consistent, but {run} consecutive panicks were contained and this session stops \
             containing them"
        ),
        PanicOutcome::UnprovableState => concat!(
            "a publication transaction was in flight and did not commit, so the analysis host ",
            "may be inconsistent and this session ends rather than answering from state it ",
            "cannot account for",
        )
        .to_string(),
    };
    // The batch a step released is out of the policy's pending set until the host
    // publishes it, so a contained panic has to say where those events went:
    // silent custody is the one thing this policy does not do with a client's
    // observations.
    let custody = match requeued {
        None => String::new(),
        Some((returned, released)) if returned == released => format!(
            "; the {released} watched-file event(s) this step had released went back to the \
             pending set unobserved"
        ),
        Some((returned, released)) => format!(
            "; {returned} of the {released} watched-file event(s) this step had released went \
             back to the pending set, and the {} beyond the policy's pending bound are counted \
             as unapplied",
            released - returned
        ),
    };
    format!(
        "contained a state-owner panic while handling {}: the panic detail was written to the \
         server's stderr and is not copied into this trace; {recovery}{custody}",
        class.subject()
    )
}

/// A capability computed synchronously on the state-owner thread; the plain
/// ok response is sent immediately.
struct Inline<P, R> {
    method: &'static str,
    compute: fn(&AnalysisSnapshot, &P) -> R,
}

/// A pure compute failure surfaced as a specific LSP error response (rename's
/// reserved-word target and invalid new name).
struct RequestFailure {
    code: ErrorCode,
    message: String,
}

/// A pooled fallible capability that first gives the host one bounded chance
/// to complete the project file table before the answering snapshot is captured
/// (roadmap `R2-RENAME-INDEX-FIRST`).
///
/// `prepare` returns the declaring file whose project table the request needs
/// loaded, or `None` when the request needs no whole-project table — an in-file
/// shape, an every-table-state refusal, an unresolvable position, or a table
/// that already proves itself. Only `Some` runs a load; it happens here, on the
/// state-owner thread, through the host's [`LoaderIo`] and never through the
/// snapshot the unchanged pure compute function answers from.
/// What one bounded preparation step must publish before a prepared request's
/// pure compute runs.
///
/// The gate decides *which* step from the request, and the state owner runs it;
/// a step that published something moves the revision (and therefore the
/// snapshot the compute answers from).
enum PrepareStep {
    /// Complete the project file table anchored at this path
    /// ([`AnalysisHost::prepare_project_answer`](crate::analysis::host::AnalysisHost::prepare_project_answer)).
    Project(PathBuf),
    /// Publish the import surface anchored at this document
    /// ([`AnalysisHost::prepare_import_surface`](crate::analysis::host::AnalysisHost::prepare_import_surface)):
    /// the anchored file's not-yet-published import targets and the SDK
    /// package entries' closure.
    ImportSurface(PathBuf),
    /// Do both, project table first: a `codeAction` can need a file the project
    /// table has not enumerated *and* an SDK/package export the import surface
    /// has not published, and neither preparation subsumes the other. Both run
    /// on the state-owner thread through the host's own gates, so each keeps
    /// its own once-per-state bound and a request whose inputs are already
    /// published reads nothing.
    ProjectAndImportSurface(PathBuf),
}

struct PooledPrepared<P, R> {
    method: &'static str,
    /// Which queue this capability's requests belong to; see
    /// [`Pooled::class`].
    class: JobClass,
    /// Whole-project reference answers must include the dependency surface being published.
    ///
    /// Set only by `textDocument/references`, the one capability whose answer
    /// historically waited for the startup import surface and prepared the
    /// member-candidate generation on every request. The cold gate beside it
    /// decides whether a particular request can skip both.
    wait_for_startup_surface: bool,
    /// The request's **cold gate**: asked from the captured
    /// snapshot before any preparation, so a provably local or static-specifier
    /// reference answer never waits for a build it cannot need. `None` is the
    /// historical behaviour for every other capability.
    cold_gate: Option<fn(&AnalysisSnapshot, &P) -> crate::features::references::ReferencesGate>,
    /// Whether the capability's gate has anything to decide *before* the
    /// published-input view is built: a table that already proves itself needs
    /// neither the view (a deep copy of the published input table,
    /// [`AnalysisHost::published_inputs_for`]) nor the gate.
    warrant: fn(&AnalysisSnapshot, &P) -> bool,
    prepare: fn(&AnalysisSnapshot, &PublishedContext<'_>, &P) -> Option<PrepareStep>,
    /// The pure compute, shared with the worker ([`PreparedCompute`]).
    compute: PreparedCompute<P, R>,
    /// An optional commit for an answer that passed the cancellation and
    /// stale-snapshot guards and is about to be sent. The semantic-token cache
    /// is written here rather than in `compute`, so an answer the client never
    /// receives can never become a delta base.
    commit: Option<PreparedCommit<P, R>>,
}

/// The compute of a prepared capability, shared with its worker.
///
/// A shared closure rather than a bare `fn` pointer because one capability's
/// **rendering** depends on a capability the client negotiated at `initialize`:
/// `textDocument/hover` answers the markup kind
/// `textDocument.hover.contentFormat` asked for, so its table entry
/// captures the negotiated kind. Every other entry captures nothing, and an
/// `Arc` is what lets the one compute be moved into the task pool's worker
/// without the handler holding lifetime-bound state.
type PreparedCompute<P, R> =
    Arc<dyn Fn(&AnalysisSnapshot, &P) -> Result<R, RequestFailure> + Send + Sync>;

/// The post-guard commit of a prepared capability: called only for an answer
/// that passed the cancellation and stale-snapshot guards and serialized
/// successfully, immediately before the response is returned for sending.
type PreparedCommit<P, R> = Arc<dyn Fn(&AnalysisSnapshot, &P, &R) + Send + Sync>;

impl<P, R> PooledPrepared<P, R> {
    /// Whether a cold-gated request has any preparation to skip: a running
    /// build, an incomplete project table, or a member-candidate generation not
    /// built for this revision. On a fully prepared hot path the answer is
    /// `false`, so the gate's parse/resolution is not paid a second time.
    fn cold_gate_owed(&self, ctx: &RequestContext<'_>) -> bool {
        if ctx.state.project.preparation.running.is_some() {
            return true;
        }
        let host = &ctx.state.project.host;
        !host.project_inputs_complete()
            || ctx.state.project.preparation.candidates.is_some()
            || ctx.state.project.preparation.candidate_attempt != Some(host.revision())
    }
}

impl<P, R> RequestHandler for PooledPrepared<P, R>
where
    P: serde::de::DeserializeOwned + Send + 'static,
    R: serde::Serialize + 'static,
{
    fn method(&self) -> &'static str {
        self.method
    }

    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool> {
        #[cfg(debug_assertions)]
        let request_id = request.id.clone();
        let params = match extract_params::<P>(self.method, &request) {
            Ok(extracted) => extracted,
            Err(response) => {
                ctx.answer_for_session(|_| response)?;
                return Ok(false);
            }
        };
        // The whole state-thread half of this capability — the preparation below
        // included — belongs to the session's boundary (design §8.4). The
        // preparation is the part that mutates the host, so a panic in it is
        // still the session's answer to give, and the boundary then asks the
        // host whether the state it was mutating is consistent enough to serve
        // on.
        //
        // The one host-level step before the answer. The gate is read off the
        // current snapshot; when it names a declaring file, the host makes one
        // budget-bounded attempt and the revision counter moves with it, so the
        // stale-snapshot guard below compares against the state the fresh
        // snapshot was captured from.
        //
        // The gate decides from the *published* inputs, so this is where the
        // per-revision view of them is opened
        // ([`AnalysisHost::published_inputs_for`]): one deep copy of the
        // published input table per revision, not per request, and the one graph
        // the gate reads is that context's own. The request's real snapshot is
        // still passed, because the gate compares the two views' parser inputs
        // before deciding anything.
        //
        // The attempt's own return value is what decides the publication, and
        // this is the only reader of it in production: only [`Loaded`] ran a
        // load, and only a load can move the host's state, so the other two
        // outcomes leave the counter where the last state-moving step put it —
        // the same "publish only when state moved" rule `didSave` follows.
        // Skipping a publication that was owed would answer `ContentModified`
        // through the guard below, so the failure mode is a loud refusal rather
        // than a request reading a table it did not earn.
        //
        // [`Loaded`]: ProjectAnswerAttempt::Loaded
        //  cold gate: decided from the request's **captured
        // snapshot** (published inputs plus the caller's overlay text, no
        // provider read) before any preparation runs. A provably local answer
        // never waits for a build and a static-specifier answer never waits for
        // the SDK/package import surface, so neither pays for preparation it
        // cannot need. Nothing is proven -> the historical gate below runs
        // unchanged, including the startup-surface wait.
        let mut gate = match self.cold_gate {
            // The classification is a document parse/resolution the worker
            // would repeat; it is only worth paying when a preparation is
            // actually owed, because only then can the gate change the
            // outcome.
            Some(gate) if self.cold_gate_owed(ctx) => {
                let snapshot = ctx
                    .state
                    .project
                    .host
                    .snapshot()
                    .with_document_uri(self.document_uri(&request).as_deref());
                gate(&snapshot, &params)
            }
            _ => crate::features::references::ReferencesGate::Project,
        };
        if gate == crate::features::references::ReferencesGate::ExactCache
            && self.wait_for_startup_surface
            && ctx.state.startup_import_surface_owed()
        {
            gate = crate::features::references::ReferencesGate::Project;
        }
        let skips_preparation = gate.skips_project_preparation();
        let preparation = if self.wait_for_startup_surface
            && !skips_preparation
            && ctx
                .state
                .project
                .preparation
                .running
                .as_ref()
                .is_some_and(|build| build.kind() == BuildKind::StartupImportSurface)
        {
            PreparationOutcome::Deferred(PreparationWait::Inputs(BuildKind::StartupImportSurface))
        } else if skips_preparation && !gate.needs_project_table() {
            // The cold gate proved the answer needs no whole-project table:
            // no build, no published-input view, no gate decision.
            PreparationOutcome::Ready
        } else {
            let declaring = {
                let snapshot = ctx
                    .state
                    .project
                    .host
                    .snapshot()
                    .with_document_uri(self.document_uri(&request).as_deref());
                if !(self.warrant)(&snapshot, &params) {
                    None
                } else {
                    let published = ctx.state.project.host.published_inputs_for(&snapshot);
                    let published_view = PublishedContext::new(&published);
                    (self.prepare)(&snapshot, &published_view, &params)
                }
            };
            declaring.map_or(PreparationOutcome::Ready, |step| {
                // the load the step names runs in the **background**.
                // The state owner decides whether anything is owed, starts or joins
                // one shared build, and parks this request until that build
                // publishes; the capability then re-evaluates its gate over the new
                // generation. The state owner never enters a provider read here.
                match step {
                    PrepareStep::Project(anchor) => ctx.state.prepare_project(vec![anchor]),
                    PrepareStep::ImportSurface(anchor) => ctx.state.prepare_import_surface(&anchor),
                    PrepareStep::ProjectAndImportSurface(anchor) => {
                        // Project table first: it can seed the anchor's own import
                        // closure, and the import surface is the next generation's
                        // work when it is still owed after the project publishes.
                        match ctx.state.prepare_project(vec![anchor.clone()]) {
                            PreparationOutcome::Deferred(kind) => {
                                PreparationOutcome::Deferred(kind)
                            }
                            PreparationOutcome::Ready => ctx.state.prepare_import_surface(&anchor),
                            PreparationOutcome::Refused(error) => {
                                PreparationOutcome::Refused(error)
                            }
                        }
                    }
                }
            })
        };
        let preparation = if matches!(preparation, PreparationOutcome::Ready)
            && self.wait_for_startup_surface
            && !skips_preparation
        {
            // The member-candidate generation covers member/SDK identities. A
            // cold-gated answer either reads one document (local) or the
            // specifier edges of project files (static specifier), so the
            // generation can contribute nothing to it.
            ctx.state.prepare_member_candidates(ctx.pool, false)
        } else {
            preparation
        };
        if let PreparationOutcome::Deferred(kind) = preparation {
            //  stage trace: the request stopped at a
            // preparation, so the wait for the generation it needs is
            // observable as `deferred` up to the re-dispatch's `prepare`.
            #[cfg(debug_assertions)]
            if let Some(observer) =
                ctx.stage_observer(self.method, &request_id, self.class, gate.trace_name())
            {
                observer.observe("deferred");
            }
            ctx.defer_request(Message::Request(request), kind);
            return Ok(false);
        }
        if let PreparationOutcome::Refused(error) = preparation {
            ctx.answer_for_session(|id| {
                error_response(
                    id.clone(),
                    ErrorCode::RequestFailed,
                    format!(
                        "the request was refused before provider work because {error}; retry after \
                         retired-generation capacity is available"
                    ),
                )
            })?;
            return Ok(false);
        }
        // the prepare step above may have **superseded** the build a
        // pending `arkts/reloadProject` is waiting on
        // ([`AnalysisHost::prepare_project_answer`] abandons the cursor). The
        // build will never reach a terminal step after that, so
        // [`advance_project_build`](ServerState::advance_project_build) returns
        // `false` forever and the reload would wait for a response nothing can
        // send. Answer it here, where the supersession is observable.
        if !ctx.state.project.host.build_in_flight() && ctx.state.project.pending_reload.is_some() {
            ctx.state.abandon_pending_reload(ctx.connection);
        }
        let sender = ctx.connection.sender.clone();
        // The generation is **derived** state, so it is read live from the host
        // here and stamped onto the snapshot the answer runs over;
        // see `Pooled::handle`. It is read before the claim is taken over, so a
        // panic while the answer's own snapshot is assembled is still the
        // session's to answer.
        let snapshot = ctx
            .state
            .project
            .host
            .snapshot()
            .with_document_uri(self.document_uri(&request).as_deref());
        let snapshot = snapshot.with_load_generation(ctx.state.project.host.gate_load_generation());
        // the cancellation flag travels with the snapshot; see
        // `Pooled::handle`.
        let cancellation = ctx.registered_claim().pending().cancellation_token();
        let snapshot = match cancellation {
            Some(token) => snapshot.with_cancellation(token),
            None => snapshot,
        };
        let compute = Arc::clone(&self.compute);
        let commit = self.commit.clone();
        let current_revision = ctx.state.project.current_revision.clone();
        let cancels = ctx.cancels.clone();
        // the prepared snapshot the answer will run over exists —
        // the state-owner half of this request (params, gate, preparation and
        // capture) is the prepare phase.
        #[cfg(debug_assertions)]
        let observer = ctx.stage_observer(self.method, &request_id, self.class, gate.trace_name());
        #[cfg(debug_assertions)]
        if let Some(observer) = &observer {
            observer.observe("prepare");
        }
        // From here a worker owns the answer (see `Pooled`): the entry becomes
        // its own before the job can be picked up.
        let job_key = ctx.registered_claim().pending().key();
        ctx.registered_claim().claim();
        let answer_id = ctx.registered_claim().pending().schedule();
        ctx.connection
            .sender
            .note_class(&answer_id, self.class.as_str());
        let job_id = answer_id.clone();
        let refusal_id = answer_id.clone();
        // the eviction settlement of a prepared request; see
        // `Pooled::handle`.
        let evicted_id = answer_id.clone();
        let evicted_cancels = ctx.cancels.clone();
        let evicted_sender = ctx.connection.sender.clone();
        #[cfg(debug_assertions)]
        let job_observer = observer.clone();
        let scheduled = ctx.pool.spawn_keyed(
            job_key,
            self.class,
            move || {
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("start");
                }
                // Lock waits inside this compute are recorded as their own
                // `lock_wait` stage, attributed to this request.
                #[cfg(debug_assertions)]
                let _lock_scope = job_observer
                    .as_ref()
                    .map(StageObserver::lock_wait_scope)
                    .map(crate::trace::install_lock_wait_scope);
                let run = || {
                    contained_response(job_id, &cancels, || {
                        pooled_fallible_response(
                            &snapshot,
                            &current_revision,
                            &cancels,
                            answer_id,
                            params,
                            move |snapshot, params| compute(snapshot, params),
                            move |snapshot, params, result| {
                                if let Some(commit) = &commit {
                                    commit(snapshot, params, result);
                                }
                            },
                        )
                    })
                };
                #[cfg(debug_assertions)]
                let (response, query_work) = match &job_observer {
                    Some(observer) if observer.method == "textDocument/references" => {
                        // The candidate counters and the occurrence-scan groups
                        // nest: each scope restores the outer one, so the two
                        // readings describe the same worker closure (issue
                        let ((response, navigation), work) =
                            crate::analysis::member_candidates::measure_request_work(|| {
                                crate::features::navigation::measure_navigation_work(run)
                            });
                        (response, Some((work, Some(navigation))))
                    }
                    Some(observer) if observer.method == "textDocument/hover" => {
                        let (response, work) =
                            crate::analysis::member_candidates::measure_request_work(run);
                        (response, Some((work, None)))
                    }
                    _ => (run(), None),
                };
                #[cfg(not(debug_assertions))]
                let response = run();
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("compute_end");
                    if let Some((work, navigation)) = query_work {
                        let stage = if navigation.is_some() {
                            "reference_work"
                        } else {
                            "hover_work"
                        };
                        let mut fields = crate::trace::record::stage_with_context(
                            stage,
                            &observer.request,
                            &crate::trace::record::StageContext {
                                method: observer.method,
                                revision: observer.revision,
                                queue_depth: observer.pending.load(Ordering::Acquire),
                                class: Some(observer.class),
                                temperature: Some(observer.temperature),
                                gate: Some(observer.gate),
                            },
                        );
                        fields.insert("work".to_owned(), serde_json::json!(work));
                        fields.insert(
                            "provider_reads".to_owned(),
                            serde_json::json!(snapshot.provider_reads()),
                        );
                        if let Some(navigation) = navigation {
                            fields.insert("navigation".to_owned(), serde_json::json!(navigation));
                            // The result's completeness is the captured snapshot's
                            // own claim, recorded beside the work counters so a
                            // non-empty answer is never read without the table it
                            // was complete for.
                            fields.insert(
                                "completeness".to_owned(),
                                serde_json::json!({
                                    "project_inputs_complete": snapshot.project_inputs_complete(),
                                    "table_files": snapshot.known_paths().len(),
                                }),
                            );
                        }
                        observer.tap.record(fields);
                    }
                    observer.observe("serialize_start");
                }
                let sent = sender.send(Message::Response(response));
                #[cfg(debug_assertions)]
                if let Some(observer) = &job_observer {
                    observer.observe("serialize_end");
                }
                let _ = sent;
            },
            move || settle_unqueued(&evicted_cancels, &evicted_sender, evicted_id),
        );
        match &scheduled {
            Ok(()) =>
            {
                #[cfg(debug_assertions)]
                if let Some(observer) = &observer {
                    observer.observe("enqueued");
                }
            }
            Err(unavailable) => {
                ctx.cancels.finish(&refusal_id);
                ctx.connection
                    .sender
                    .send(Message::Response(error_response(
                        refusal_id,
                        ErrorCode::InternalError,
                        format!("request could not be scheduled: {unavailable}"),
                    )))?;
            }
        }
        Ok(false)
    }
}

impl<P, R> RequestHandler for Inline<P, R>
where
    P: serde::de::DeserializeOwned,
    R: serde::Serialize,
{
    fn method(&self) -> &'static str {
        self.method
    }

    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool> {
        let params = match extract_params::<P>(self.method, &request) {
            Ok(extracted) => extracted,
            Err(response) => {
                ctx.answer_for_session(|_| response)?;
                return Ok(false);
            }
        };
        // A synchronous capability answers on this thread, so it takes the
        // answer over the moment it starts: from here a panic in the compute is
        // answered by [`contained_response`] exactly as a pooled request's is.
        // The claim's entry is closed below, because no worker will ever finish
        // it.
        //
        // The compute reads an immutable snapshot and writes nothing, so
        // `AssertUnwindSafe` is asserted over a body that cannot leave shared
        // state half-updated. Serialising the answer is inside the container
        // too: a serialisation failure is answered with an internal error
        // instead of ending the session (the request is over either way, and only
        // a transport send failure is genuinely fatal).
        let compute = self.compute;
        let cancels = ctx.cancels;
        let id = ctx.registered_claim().id().clone();
        ctx.registered_claim().claim();
        let response = contained_response(id.clone(), cancels, || {
            let snapshot = ctx
                .state
                .project
                .host
                .snapshot()
                .with_document_uri(self.document_uri(&request).as_deref());
            let result = compute(&snapshot, &params);
            match serde_json::to_value(result) {
                Ok(value) => Response::new_ok(id.clone(), value),
                Err(error) => error_response(
                    id.clone(),
                    ErrorCode::InternalError,
                    format!("the answer could not be serialised: {error}"),
                ),
            }
        });
        ctx.registered_claim().pending().refuse();
        ctx.connection.sender.send(Message::Response(response))?;
        Ok(false)
    }
}

/// Consume `request` and deserialize its params; on invalid params, produce the
/// `InvalidParams` error response.
///
/// The request id is **not** returned: the loop's [`AnswerClaim`] owns it, and
/// returning a second copy would invite a handler to answer an id the claim does
/// not know about.
fn extract_params<P>(method: &'static str, request: &Request) -> Result<P, Response>
where
    P: serde::de::DeserializeOwned,
{
    let id = request.id.clone();
    // Deserialized from a borrow rather than by consuming the request: a
    // prepared capability that defers keeps the message for its re-dispatch
    // which needs the request to survive this step.
    match serde_json::from_value::<P>(request.params.clone()) {
        Ok(params) => Ok(params),
        Err(_) => Err(error_response(
            id,
            ErrorCode::InvalidParams,
            format!("invalid {method} params"),
        )),
    }
}

/// The session-wide slot holding the persistent generation's occurrence posting
///
/// The state owner refreshes it after every index observation; a worker reads it
/// when its capability's pure compute runs. The posting carries the revision it
/// was derived from, and [`posting_for`] discards it unless that revision is the
/// captured snapshot's, so a request can never answer from another generation's
/// rows. The slot is empty in a session that did not enable the index, which is
/// the historical behaviour.
type PostingSlot = Arc<Mutex<Option<crate::index::persistent_host::PostingSnapshot>>>;

/// The posting to answer a captured snapshot with, or `None` when the slot is
/// empty, poisoned, or holds a generation that cannot be proven to describe the
/// snapshot.
///
/// The exact-revision case is the original guard: the generation was observed at
/// this very snapshot. Any other revision first asks
/// [`PostingSnapshot::adjusted_for`](crate::index::persistent_host::PostingSnapshot::adjusted_for)
/// for an overlay-adjusted view, which reuses the generation only when the
/// host's input-move log proves the files it was derived from did not move; an
/// unprovable generation answers `None` and the consumer falls back to the live
/// enumeration. The adjusted view is cheap (a shared [`Arc`] and a
/// small delta), so no request re-folds the generation.
fn posting_for(
    slot: &PostingSlot,
    snapshot: &AnalysisSnapshot,
) -> Option<crate::index::OccurrencePosting> {
    let Some(posting) = slot.lock().ok().and_then(|guard| guard.clone()) else {
        #[cfg(debug_assertions)]
        crate::features::navigation::record_posting_view("unavailable");
        return None;
    };
    if posting.revision() == snapshot.revision {
        #[cfg(debug_assertions)]
        crate::features::navigation::record_posting_view(if posting.posting().is_complete() {
            "exact"
        } else {
            "exact_incomplete"
        });
        return Some(posting.posting().clone());
    }
    let adjusted = posting.adjusted_for(snapshot);
    #[cfg(debug_assertions)]
    crate::features::navigation::record_posting_view(match &adjusted {
        Some(view) if view.is_complete() => "adjusted",
        Some(_) => "adjusted_incomplete",
        None => "revision_refused",
    });
    adjusted
}

/// [`posting_for`] restricted to the exact revision, without a snapshot: the
/// revision guard the request table relied on before the overlay-adjusted view
/// existed. Kept for the guard tests, which own no snapshot.
#[cfg(test)]
fn posting_at_revision(
    slot: &PostingSlot,
    revision: u64,
) -> Option<crate::index::OccurrencePosting> {
    let posting = slot.lock().ok().and_then(|guard| guard.clone())?;
    (posting.revision() == revision).then(|| posting.posting().clone())
}

/// The handler table: one entry per served request method, plus the test-only
/// panicking capability of a test build (see [`PANIC_METHOD`]). A production
/// build's table is exactly the capabilities [`super::capabilities`] advertises.
/// Build the request table for one session.
///
/// Two entries depend on facts the session fixed before the first request:
/// `textDocument/hover`'s rendering follows the markup kind the client
/// negotiated, and `textDocument/diagnostic` runs the check
/// profile the session's **scope** implies — the full pipeline
/// when a project is served, the syntax-only profile when the workspace is
/// served detached. Both are captured here, so no request reconstructs them.
#[cfg(test)]
#[cfg(test)]
fn handler_table(
    hover_markup: lsp_types::MarkupKind,
    diagnostic_profile: CheckProfile,
) -> Vec<Box<dyn RequestHandler>> {
    handler_table_with_posting(hover_markup, diagnostic_profile, Arc::new(Mutex::new(None)))
}

/// The production request routes the session's handler table serves.
///
/// This is the handler fact the dispatch symmetry test and the coverage audit
/// both consume: the test-only panic hooks are `#[cfg(test)]`-gated out of
/// every production table and advertised by nothing.
#[cfg(test)]
pub(crate) fn handled_request_methods() -> Vec<&'static str> {
    handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full)
        .iter()
        .map(|handler| handler.method())
        .filter(|method| !TEST_ONLY_REQUEST_METHODS.contains(method))
        .collect()
}

/// [`handler_table`] with the session's shared posting slot.
///
/// Only `textDocument/references` and `textDocument/rename` consume it; every
/// other capability's compute is the same closure a posting-less session uses.
#[cfg(test)]
fn handler_table_with_posting(
    hover_markup: lsp_types::MarkupKind,
    diagnostic_profile: CheckProfile,
    posting: PostingSlot,
) -> Vec<Box<dyn RequestHandler>> {
    handler_table_with_log(
        hover_markup,
        diagnostic_profile,
        posting,
        None,
        false,
        Arc::new(Mutex::new(SemanticTokensCache::default())),
    )
}

/// [`handler_table_with_posting`] with the session's trace policy.
///
/// Formatting is the one pooled capability that reports a refusal as a trace
/// line: its response is always an edit array, so the failure channel is the
/// session log the worker can still reach through the policy.
fn handler_table_with_log(
    hover_markup: lsp_types::MarkupKind,
    diagnostic_profile: CheckProfile,
    posting: PostingSlot,
    trace_policy: Option<TracePolicy>,
    workspace_symbol_resolve: bool,
    semantic_tokens: Arc<Mutex<SemanticTokensCache>>,
) -> Vec<Box<dyn RequestHandler>> {
    vec![
        // `textDocument/diagnostic` is the capability whose routing and result
        // assembly live in their owner: the document-kind policy, the closed
        // buffer rule and the result-id identity are
        // `features::routing`'s. This table contributes the
        // session's fixed check profile and the pool class; nothing here
        // decides which pipeline answers a document or how its report is
        // composed.
        Box::new(Pooled::<
            lsp_types::DocumentDiagnosticParams,
            lsp_types::DocumentDiagnosticReportResult,
        > {
            method: "textDocument/diagnostic",
            class: JobClass::Background,
            compute: Arc::new(move |snapshot, params| {
                crate::features::routing::pull_document_diagnostics(
                    snapshot,
                    params,
                    diagnostic_profile,
                )
            }),
        }),
        // `workspace/diagnostic` is its own executor rather than a plain
        // `Pooled` compute: its one prepare step runs on the state owner, and
        // its compute streams bounded `$/progress` partial results and checks
        // cancellation between targets. See [`WorkspaceQuery`].
        Box::new(WorkspaceQuery::Diagnostics),
        Box::new(WorkspaceQuery::Symbols(workspace_symbol_resolve)),
        // Every position-based capability below is `PooledPrepared`: its answer
        // may need a file the published inputs do not hold yet, so the gate
        // earns one bounded load first and the compute then runs over the
        // published snapshot, which cannot read (`R1-NO-QUERY-IO`). The warrant
        // makes a request whose table is already complete pay nothing.
        Box::new(PooledPrepared::<
            lsp_types::GotoDefinitionParams,
            Option<lsp_types::GotoDefinitionResponse>,
        > {
            method: "textDocument/definition",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::GotoDefinitionParams>,
            prepare: prepare_project_definition,
            commit: None,
            compute: Arc::new(compute_definition_prepared),
        }),
        // The three remaining semantic-navigation questions share the same
        // gate and preparation as `definition`; their semantics live in
        // `features::navigation_targets`.
        Box::new(PooledPrepared::<
            lsp_types::GotoDefinitionParams,
            Option<lsp_types::GotoDefinitionResponse>,
        > {
            method: "textDocument/declaration",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::GotoDefinitionParams>,
            prepare: prepare_project_definition,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_declaration(snapshot, params))
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::GotoDefinitionParams,
            Option<lsp_types::GotoDefinitionResponse>,
        > {
            method: "textDocument/typeDefinition",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::GotoDefinitionParams>,
            prepare: prepare_project_definition,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_type_definition(snapshot, params))
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::GotoDefinitionParams,
            Option<lsp_types::GotoDefinitionResponse>,
        > {
            method: "textDocument/implementation",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::GotoDefinitionParams>,
            prepare: prepare_project_definition,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                routing::document_implementation(snapshot, params).map_err(implementation_failure)
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::CallHierarchyPrepareParams,
            Option<Vec<lsp_types::CallHierarchyItem>>,
        > {
            method: "textDocument/prepareCallHierarchy",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::CallHierarchyPrepareParams>,
            prepare: prepare_project_call_hierarchy_prepare,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_prepare_call_hierarchy(snapshot, params))
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::CallHierarchyIncomingCallsParams,
            Option<Vec<lsp_types::CallHierarchyIncomingCall>>,
        > {
            method: "callHierarchy/incomingCalls",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::CallHierarchyIncomingCallsParams>,
            prepare: prepare_project_call_hierarchy_incoming,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                routing::document_incoming_calls(snapshot, params).map_err(call_hierarchy_failure)
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::CallHierarchyOutgoingCallsParams,
            Option<Vec<lsp_types::CallHierarchyOutgoingCall>>,
        > {
            method: "callHierarchy/outgoingCalls",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::CallHierarchyOutgoingCallsParams>,
            prepare: prepare_project_call_hierarchy_outgoing,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                routing::document_outgoing_calls(snapshot, params).map_err(call_hierarchy_failure)
            }),
        }),
        // Inlay hints are per-viewport answers over the shared inference facts
        // the analysis scan visits only bodies intersecting the
        // request range, so the plain pooled executor is the right shape — no
        // whole-project preparation is needed, and an unpublished target simply
        // answers nothing. `inlayHint/resolve` carries its envelope in the
        // hint's versioned `data`, so it is pooled for the same reason.
        //
        // `InlayHint[]` has no `isIncomplete`, so a capped answer would look
        // complete to the client. The capability therefore reports the product
        // bound once, as the same bounded `window/logMessage` formatting uses
        // for its refusals: a constant message (no client data in it), and
        // never gated by the trace policy.
        //
        // The notice is a **commit**, not a compute side effect: the executor
        // runs it only for the answer it actually sends, after the
        // cancellation and stale-snapshot guards, so a discarded answer never
        // tells the client it was truncated. The preparation hook is the
        // executor's, and this capability needs none — its facts are published
        // or the answer fails closed.
        Box::new(PooledPrepared::<
            lsp_types::InlayHintParams,
            crate::features::inlay_hints::InlayHintAnswer,
        > {
            method: "textDocument/inlayHint",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: no_project_preparation,
            prepare: no_prepare_step,
            commit: {
                let policy = trace_policy.clone();
                Some(Arc::new(
                    move |_snapshot,
                          _params,
                          answer: &crate::features::inlay_hints::InlayHintAnswer| {
                        if answer.truncated
                            && let Some(policy) = &policy
                        {
                            policy.emit_user_error(INLAY_HINT_TRUNCATION_NOTICE.to_string());
                        }
                    },
                ))
            },
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_inlay_hints(snapshot, params))
            }),
        }),
        Box::new(Pooled::<lsp_types::InlayHint, lsp_types::InlayHint> {
            method: "inlayHint/resolve",
            class: JobClass::Interactive,
            compute: Arc::new(routing::resolve_inlay_hint),
        }),
        // Type hierarchy: prepare is a caret query, and the two
        // edge requests read the same nominal heritage model. Supertypes and
        // subtypes carry their identity in `item.data`, so their preparation
        // anchors at `item.uri` rather than `textDocument.uri`.
        Box::new(PooledPrepared::<
            lsp_types::TypeHierarchyPrepareParams,
            Option<Vec<lsp_types::TypeHierarchyItem>>,
        > {
            method: "textDocument/prepareTypeHierarchy",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::TypeHierarchyPrepareParams>,
            prepare: prepare_type_hierarchy_prepare,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_prepare_type_hierarchy(snapshot, params))
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::TypeHierarchySupertypesParams,
            Option<Vec<lsp_types::TypeHierarchyItem>>,
        > {
            method: "typeHierarchy/supertypes",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::TypeHierarchySupertypesParams>,
            prepare: prepare_type_hierarchy_supertypes,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                routing::document_type_hierarchy_supertypes(snapshot, params)
                    .map_err(type_hierarchy_failure)
            }),
        }),
        Box::new(PooledPrepared::<
            lsp_types::TypeHierarchySubtypesParams,
            Option<Vec<lsp_types::TypeHierarchyItem>>,
        > {
            method: "typeHierarchy/subtypes",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::TypeHierarchySubtypesParams>,
            prepare: prepare_type_hierarchy_subtypes,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                routing::document_type_hierarchy_subtypes(snapshot, params)
                    .map_err(type_hierarchy_failure)
            }),
        }),
        Box::new(
            PooledPrepared::<lsp_types::ReferenceParams, Vec<lsp_types::Location>> {
                method: "textDocument/references",
                class: JobClass::Interactive,
                wait_for_startup_surface: true,
                cold_gate: Some(references_cold_gate),
                warrant: project_first_warranted::<lsp_types::ReferenceParams>,
                prepare: prepare_project_references,
                commit: None,
                compute: {
                    let posting = Arc::clone(&posting);
                    Arc::new(move |snapshot, params| {
                        let posting = posting_for(&posting, snapshot);
                        Ok(routing::document_references(
                            snapshot,
                            params,
                            posting.as_ref(),
                        ))
                    })
                },
            },
        ),
        Box::new(
            PooledPrepared::<lsp_types::HoverParams, Option<lsp_types::Hover>> {
                method: "textDocument/hover",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: project_first_warranted::<lsp_types::HoverParams>,
                prepare: prepare_project_hover,
                commit: None,
                // The one compute whose **rendering** follows a negotiated
                // client capability: the session's hover markup kind is
                // captured here, so every answer this table produces declares
                // the kind the client asked for.
                compute: Arc::new(move |snapshot, params| {
                    compute_hover_prepared(snapshot, params, hover_markup.clone())
                }),
            },
        ),
        Box::new(PooledPrepared::<
            lsp_types::DocumentHighlightParams,
            Vec<lsp_types::DocumentHighlight>,
        > {
            method: "textDocument/documentHighlight",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::DocumentHighlightParams>,
            prepare: prepare_project_document_highlight,
            commit: None,
            compute: Arc::new(compute_document_highlight_prepared),
        }),
        // Both rename entry points get the same index-first preparation, so
        // `prepareRename` advertises exactly the positions `rename` answers
        // (roadmap `R2-RENAME-INDEX-FIRST`).
        Box::new(PooledPrepared::<
            lsp_types::TextDocumentPositionParams,
            Option<lsp_types::PrepareRenameResponse>,
        > {
            method: "textDocument/prepareRename",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: index_first_warranted::<lsp_types::TextDocumentPositionParams>,
            prepare: prepare_rename_index_first,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_prepare_rename(snapshot, params))
            }),
        }),
        Box::new(
            PooledPrepared::<lsp_types::RenameParams, Option<lsp_types::WorkspaceEdit>> {
                method: "textDocument/rename",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: index_first_warranted::<lsp_types::RenameParams>,
                prepare: rename_index_first,
                commit: None,
                compute: {
                    let posting = Arc::clone(&posting);
                    Arc::new(move |snapshot, params| {
                        let posting = posting_for(&posting, snapshot);
                        routing::document_rename(snapshot, params, posting.as_ref())
                            .map_err(rename_failure)
                    })
                },
            },
        ),
        // `workspace/willRenameFiles` answers the client's pre-rename question
        // with the edits that keep static relative imports and re-exports
        // pointing at the renamed files. The answer is whole-project (an
        // importer outside the file table cannot be enumerated), so the request
        // earns the project table with the same bounded, one-attempt-per-state
        // preparation `definition` and `rename` use; the pure compute then
        // refuses rather than returning a partial edit set when the table is
        // still incomplete.
        Box::new(
            PooledPrepared::<lsp_types::RenameFilesParams, Option<lsp_types::WorkspaceEdit>> {
                method: "workspace/willRenameFiles",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: project_first_warranted::<lsp_types::RenameFilesParams>,
                prepare: prepare_will_rename_files,
                commit: None,
                compute: Arc::new(|snapshot, params| {
                    crate::features::file_rename::will_rename_files(snapshot, params)
                        .map_err(file_rename_failure)
                }),
            },
        ),
        Box::new(PooledPrepared::<
            lsp_types::SignatureHelpParams,
            Option<lsp_types::SignatureHelp>,
        > {
            method: "textDocument/signatureHelp",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: project_first_warranted::<lsp_types::SignatureHelpParams>,
            prepare: prepare_project_signature_help,
            commit: None,
            compute: Arc::new(|snapshot, params| {
                Ok(routing::document_signature_help(snapshot, params))
            }),
        }),
        // Completion and code action both read the import surface, so both are
        // prepared the same way: the gate publishes the bounded import surface
        // first and the pure compute then answers from the frozen snapshot. A
        // code action additionally completes the project table when it still
        // needs it, because its candidate may be a project-file export the
        // table has not enumerated.
        Box::new(
            PooledPrepared::<lsp_types::CompletionParams, lsp_types::CompletionList> {
                method: "textDocument/completion",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: import_surface_warranted::<lsp_types::CompletionParams>,
                prepare: prepare_import_completion,
                commit: None,
                compute: Arc::new(compute_completion_prepared),
            },
        ),
        // `completionItem/resolve` params *are* the completion item, and the
        // answer is the item with its lazily derived fields filled in.
        Box::new(
            Pooled::<lsp_types::CompletionItem, lsp_types::CompletionItem> {
                method: "completionItem/resolve",
                class: JobClass::Interactive,
                compute: Arc::new(routing::resolve_completion_item),
            },
        ),
        // Whole-document and range formatting share the //
        // backends; this layer only maps options and UTF-16 ranges. A refusal
        // is `[]` plus one bounded log, never a destructive edit.
        Box::new(
            Pooled::<lsp_types::DocumentFormattingParams, Vec<lsp_types::TextEdit>> {
                method: "textDocument/formatting",
                class: JobClass::Interactive,
                compute: {
                    let policy = trace_policy.clone();
                    Arc::new(move |snapshot, params| {
                        let outcome = routing::document_formatting(snapshot, params);
                        if let (Some(policy), Some(notice)) = (&policy, outcome.notice) {
                            trace(policy, notice);
                        }
                        outcome.edits
                    })
                },
            },
        ),
        Box::new(
            Pooled::<lsp_types::DocumentRangeFormattingParams, Vec<lsp_types::TextEdit>> {
                method: "textDocument/rangeFormatting",
                class: JobClass::Interactive,
                compute: {
                    let policy = trace_policy.clone();
                    Arc::new(move |snapshot, params| {
                        let outcome = routing::document_range_formatting(snapshot, params);
                        if let (Some(policy), Some(notice)) = (&policy, outcome.notice) {
                            trace(policy, notice);
                        }
                        outcome.edits
                    })
                },
            },
        ),
        Box::new(
            PooledPrepared::<lsp_types::CodeActionParams, Vec<lsp_types::CodeAction>> {
                method: "textDocument/codeAction",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: import_surface_warranted::<lsp_types::CodeActionParams>,
                prepare: prepare_code_action,
                commit: None,
                compute: Arc::new(compute_code_actions_prepared),
            },
        ),
        Box::new(Inline::<
            lsp_types::DocumentSymbolParams,
            Option<lsp_types::DocumentSymbolResponse>,
        > {
            method: "textDocument/documentSymbol",
            compute: routing::document_outline,
        }),
        Box::new(
            Inline::<lsp_types::FoldingRangeParams, Vec<lsp_types::FoldingRange>> {
                method: "textDocument/foldingRange",
                compute: routing::document_folding_ranges,
            },
        ),
        // Selection expansion and linked editing are caret-local CST queries
        // like the outline and folding: they read the open buffer's frozen
        // parse and answer synchronously, so neither takes a pool slot.
        Box::new(
            Inline::<lsp_types::SelectionRangeParams, Option<Vec<lsp_types::SelectionRange>>> {
                method: "textDocument/selectionRange",
                compute: routing::document_selection_ranges,
            },
        ),
        Box::new(Inline::<
            lsp_types::LinkedEditingRangeParams,
            Option<lsp_types::LinkedEditingRanges>,
        > {
            method: "textDocument/linkedEditingRange",
            compute: routing::document_linked_editing_ranges,
        }),
        // Document links are whole-document answers over the frozen inputs:
        // the module graph's selected specifiers and the resolved resource
        // targets for a source file, the frozen path index and resource
        // visibility for a configuration file. The preparation gate publishes
        // the queried document's reachable closure first, exactly as
        // `definition` does for the same import targets; the compute then reads
        // no provider and a target the snapshot did not prove is not linked.
        Box::new(
            PooledPrepared::<lsp_types::DocumentLinkParams, Vec<lsp_types::DocumentLink>> {
                method: "textDocument/documentLink",
                class: JobClass::Interactive,
                wait_for_startup_surface: false,
                cold_gate: None,
                warrant: project_first_warranted::<lsp_types::DocumentLinkParams>,
                prepare: prepare_project_document_link,
                commit: None,
                compute: Arc::new(|snapshot, params| Ok(routing::document_links(snapshot, params))),
            },
        ),
        // Semantic tokens are a full-document classification: they read the
        // open document's own CST, binder and namespace index, plus the
        // module graph for import/ambient identity and the ArkUI HIR for
        // component calls. Both the anchor's import targets and the SDK
        // ambient surface must be published before the pure compute runs, so
        // this is a prepared capability with the same gate completion and
        // code action take; the compute itself never reads the provider.
        Box::new(PooledPrepared::<
            lsp_types::SemanticTokensParams,
            Option<lsp_types::SemanticTokensResult>,
        > {
            method: "textDocument/semanticTokens/full",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: import_surface_warranted::<lsp_types::SemanticTokensParams>,
            prepare: prepare_semantic_tokens,
            compute: Arc::new(|snapshot, params| {
                Ok(super::semantic_tokens::full_tokens(snapshot, params))
            }),
            // The cache is written only after the cancellation and
            // stale-snapshot guards pass, never from inside the compute.
            commit: {
                let cache = Arc::clone(&semantic_tokens);
                Some(Arc::new(move |snapshot, params, result| {
                    if let Some(lsp_types::SemanticTokensResult::Tokens(tokens)) = result {
                        super::semantic_tokens::remember_answer(
                            &cache,
                            snapshot,
                            params.text_document.uri.as_str(),
                            tokens,
                        );
                    }
                }))
            },
        }),
        // The delta answer diffs the retained previous absolute token
        // sequence against the current full answer; the cache belongs to the
        // session (`super::semantic_tokens`), not the snapshot, because a
        // previous answer outlives the snapshot it was computed from.
        Box::new(PooledPrepared::<
            lsp_types::SemanticTokensDeltaParams,
            Option<super::semantic_tokens::DeltaAnswer>,
        > {
            method: "textDocument/semanticTokens/full/delta",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: import_surface_warranted::<lsp_types::SemanticTokensDeltaParams>,
            prepare: prepare_semantic_tokens_delta,
            // Reading the base is compute; writing the new answer is the
            // post-guard commit below, so a discarded delta never replaces a
            // base.
            compute: {
                let cache = Arc::clone(&semantic_tokens);
                Arc::new(move |snapshot, params| {
                    Ok(super::semantic_tokens::delta_tokens(
                        snapshot, params, &cache,
                    ))
                })
            },
            commit: {
                let cache = Arc::clone(&semantic_tokens);
                Some(Arc::new(move |snapshot, params, answer| {
                    if let Some(answer) = answer
                        && let Some(current) = answer.current()
                    {
                        super::semantic_tokens::remember_answer(
                            &cache,
                            snapshot,
                            params.text_document.uri.as_str(),
                            current,
                        );
                    }
                }))
            },
        }),
        // A range request classifies only the tokens intersecting the
        // requested span over the same absolute-token model as `full`; it has
        // no `resultId` because the protocol has no range delta.
        Box::new(PooledPrepared::<
            lsp_types::SemanticTokensRangeParams,
            Option<lsp_types::SemanticTokensRangeResult>,
        > {
            method: "textDocument/semanticTokens/range",
            class: JobClass::Interactive,
            wait_for_startup_surface: false,
            cold_gate: None,
            warrant: import_surface_warranted::<lsp_types::SemanticTokensRangeParams>,
            prepare: prepare_semantic_tokens_range,
            compute: Arc::new(compute_semantic_tokens_range_prepared),
            commit: None,
        }),
        // `workspace/symbol` is a whole-project answer: the capability is
        // advertised, but the compute refuses (RequestFailed) when the project
        // generation or the declaration catalog cannot prove completeness,
        // because the request has no `isIncomplete` field. The catalog is the
        // compact projection of the one declaration index; nothing here scans
        // the project a second time. It is its own executor only because it
        // honours the client's work-done and partial-result tokens.
        Box::new(
            Pooled::<lsp_types::WorkspaceSymbol, lsp_types::WorkspaceSymbol> {
                method: "workspaceSymbol/resolve",
                class: JobClass::Interactive,
                compute: Arc::new(|snapshot, symbol| {
                    crate::features::workspace_symbol::resolve_workspace_symbol(
                        snapshot,
                        symbol.clone(),
                    )
                }),
            },
        ),
        // The one standard command surface. The handler only validates and
        // delegates; reload and unload are the same state-owner paths the
        // deprecated reload request and the workspace host use.
        Box::new(ProjectCommand),
        // The test-only capability behind `PANIC_METHOD`: a request whose
        // computation panics on purpose, so a test can drive a real panic
        // through the same pooled path every production capability takes.
        // `#[cfg(test)]` keeps it out of every production build — the method is
        // not in the binary's table and no capability advertises it.
        #[cfg(test)]
        Box::new(Pooled::<serde_json::Value, serde_json::Value> {
            method: PANIC_METHOD,
            class: JobClass::Interactive,
            compute: Arc::new(compute_test_panic),
        }),
        // The same injection point for the **synchronous** path: an `Inline`
        // capability that panics, so a test can pin that the advertised
        // synchronous capabilities answer a panic instead of ending the
        // session (W20).
        #[cfg(test)]
        Box::new(Inline::<serde_json::Value, serde_json::Value> {
            method: PANIC_INLINE_METHOD,
            compute: compute_test_panic_inline,
        }),
    ]
}

/// The request method the test-only panicking capability answers.
#[cfg(test)]
const PANIC_METHOD: &str = "test/panic";

/// The request method the test-only panicking **Inline** capability answers.
#[cfg(test)]
const PANIC_INLINE_METHOD: &str = "test/panicInline";

/// The notification method the test-only **state-owner** panic answers: a
/// notification handled on the state main thread, so a test can pin that a
/// state-owner panic ends the session rather than serving a possibly-torn
/// `AnalysisHost` (W20's registered bound).
#[cfg(test)]
const PANIC_NOTIFICATION_METHOD: &str = "test/panicNotification";

/// Every **request** method that exists only in a `#[cfg(test)]` build.
///
/// The advertised⇔handled cross-check subtracts this list from the handler
/// table, because a test hook is deliberately advertised by nothing. Naming the
/// surface once means a new hook is added here rather than at the filter site —
/// the reconciliation with W20's `test/panicInline`, which the earlier
/// single-name filter missed.
#[cfg(test)]
const TEST_ONLY_REQUEST_METHODS: &[&str] = &[PANIC_METHOD, PANIC_INLINE_METHOD];

/// [`PANIC_METHOD`]'s compute function: it panics with the request's own params
/// as the message, so a test can check that the panic's message reached the
/// response.
#[cfg(test)]
fn compute_test_panic(
    _snapshot: &AnalysisSnapshot,
    params: &serde_json::Value,
) -> serde_json::Value {
    let message = params.as_str().unwrap_or("test panic without a message");
    panic!("{message}");
}

/// [`PANIC_INLINE_METHOD`]'s compute function: the same injection through the
/// synchronous handler, which has no task pool around it.
#[cfg(test)]
fn compute_test_panic_inline(
    _snapshot: &AnalysisSnapshot,
    params: &serde_json::Value,
) -> serde_json::Value {
    let message = params
        .as_str()
        .unwrap_or("test inline panic without a message");
    panic!("{message}");
}

// ---------------------------------------------------------------------------
// The notification policy, in one place: what the session does with a
// notification it cannot honour, and why.
// ---------------------------------------------------------------------------
//
// A notification has no id. There is nobody to answer, the protocol has no
// error channel for it, and the message that repairs the situation is the
// client's to send — so **no notification ends the session**, whatever is wrong
// with it. The watcher arm argued this first ("a malformed payload is dropped
// rather than taking the session down — a notification has no id, so there is
// nobody to answer, and the same events can be re-sent"); that argument is
// every notification's, and the arms below are it applied to each one instead
// of a `?` that happens to be fatal. Ending the session is strictly worse than
// dropping the event: it costs every *other* document's service, and the
// client's next request is the one that fails.
//
// The document-synchronisation notifications are the ones with a second
// question, because a document has state that a watcher event does not:
// dropping a `didChange` can leave the server's text behind the client's, and
// an answer computed from a text the user is not looking at is the one outcome
// this server must never present as its own. So the policy has two outcomes,
// and which one applies is decided by whether the notification leaves the
// server's state *correct*:
//
// * **Drop.** Nothing is recorded and the session continues. Two cases: the
//   params did not parse (a broken client — nothing identifies a document or an
//   event, so no state can be named, let alone changed), and an edit the server
//   rejected while its own text stayed right (`VersionTooOld`: the open
//   document is *ahead* of the notification, which is what a re-delivered or
//   out-of-order change looks like — nothing is diverged, and marking the
//   document would cost the client every later edit for no reason).
// * **Desynchronise.** The client and the server disagree about a document's
//   text, so the server refuses to keep building on a text it knows is not the
//   client's. Two cases, one treatment:
//   - an edit the server cannot reconstruct the client's text from
//     (`InvalidUtf16Position`: a range position names no byte of the server's
//     text — the line does not exist, or the position falls inside a surrogate
//     pair — or the two ends name an inverted range; a change computed from
//     that text can produce none of those). Such a position is **refused, not
//     clamped**: a query clamps (see `LineIndex::offset`), but an edit applied
//     at a clamped position writes text where the client named none, and the
//     batch is refused as a whole (it is one client statement, not a list of
//     independent edits — see `Document::apply_changes`). The overlay keeps the
//     last text the server could vouch for;
//   - a text past the per-file input limit
//     ([`MAX_INPUT_FILE_BYTES`], the cap every input is read under): a
//     `didOpen` of one is refused before a document is built, and a change
//     whose *result* — or the text a change is mapped into, or the text the
//     batch's changes pass through — would cross it is refused whole
//     (`EditError::TooLarge`), so the overlay keeps the text it had. The
//     running text is the case a result check alone misses; holding it is what
//     keeps a change's positions out of the `u32` inexactness of a text past
//     the cap. The transport cannot stand in for this bound — `lsp_server`
//     materialises whatever `Content-Length` the client sends — so the refusal
//     is the server's own.
//
//   One shape is **neither**: a `character` past the end of a line the text
//   has. LSP 3.17 defines it — "If the character value is greater than the line
//   length it defaults back to the line length" — so it is not a disagreement
//   to refuse, it is the position the specification says the client named. The
//   batch applies at the line's end, the URI is **not** marked, and the clamp
//   is reported ([`clamped_position_trace`]): W5-F1's defect was a clamp
//   nothing reported, not the clamp. Refusing it would cost a same-text client
//   the edit *and* the document's synchronisation, for a position the
//   specification blesses (W23-F1).
//
//   In the two desynchronising cases the URI is marked: further incremental
//   `didChange`s and `didSave`s for it are refused until the client sends a
//   text the server can agree with *whole* — a `didOpen`, or a change whose
//   batch carries a full replacement, of a text within the limit. A whole text
//   has no base to disagree about; an oversized one is refused again, which is
//   the honest answer and the one the client can act on. Which of the two
//   messages can do it depends on whether the server has the document open at
//   all: a refused `didOpen` opened nothing, so only a `didOpen` can then open
//   it, and `AnalysisHost::change` answers `NotOpen` to a full-document change
//   there. The refusals a mark can be set in are phrased by [`recovery_advice`]
//   for the state the server is actually in, so the client is never sent to a
//   message that cannot work — and an incremental-only client, which the
//   advertised `TextDocumentSyncKind::INCREMENTAL` says is the expected one, is
//   named the route it has (`didClose` + `didOpen`) rather than only the
//   full replacement a conforming incremental client is not expected to send.
//
// Why not "keep the last good text and carry on" (the shape a plain drop would
// have)? Because every later incremental change is a delta against the client's
// text, and applying deltas to a text known to be different produces a mixture
// of two documents that no version gate can catch — the server would be
// inventing a document and answering as if the client had sent it. Refusing the
// edits keeps the divergence from compounding, and the mark is what makes the
// refusal a decision rather than an accident.
//
// What the answers in the meantime are computed from is the last text the
// server could vouch for: the closest thing it has to the client's buffer, and
// for the `VersionTooOld` case literally newer than the notification. It is
// *not* claimed to be the client's buffer, and the client is told so — see
// below. **Document-scoped requests for a marked URI are refused**, not
// answered from that text: the divergence is known, so presenting the server's
// text as the document's would be exactly the authoritative-wrong-answer the
// mark exists to prevent. The gate is one `document_uri` accessor on the
// handler table plus one check in `handle_message` (`ContentModified`, the
// code the stale-snapshot guard already uses), which is why the residual this
// comment used to register is closed rather than guessed at.
//
// A request that names no document is not gated: `workspace/diagnostic` and
// `completionItem/resolve` carry no URI, and a cross-file query from *another*
// document may still read a desynchronised file's last vouched text — the
// same boundary the notification policy draws (the divergence is about one
// document's text, not about every query that can reach it).
//
// Every drop and every desynchronisation is **observable**, including the
// no-op ones: the client is sent a session trace line naming the method, the
// document when there is one, and what restores it (`trace`). A `didSave` or
// `didClose` for a URI the server has nothing open for changes nothing, and it
// is traced as the no-op it is rather than left silent (W5-F4). Necessary user
// errors (a refused oversized text, a desynchronised document) use the
// policy-independent `emit_user_error` channel instead, so `off` cannot hide
// them. A trace costs no language work, and it is
// a framed JSON-RPC notification on the same connection as every response — so
// it cannot corrupt the stream the way a raw write to stdout would (the server
// never writes to stdout outside the transport). The trace is **bounded** in
// content as well as count (`bounded_trace_text`, [`TRACE_CHARACTER_LIMIT`],
// [`TRACE_ITEM_CHARACTER_LIMIT`], [`TRACED_CLAMPED_POSITIONS`]): it echoes
// client-derived text — a URI, an import specifier that became a path — and the
// input cap allows 64 MiB of it per file, so an unbounded trace would be a
// large unsolicited message rather than a log line.
//
// What stays fatal, and why: an `initialize` the server cannot serve (the
// client is blocked on that request and must be answered — roadmap
// `R1-INIT-FAILURE-RESPONSE`), `exit` without `shutdown` (the protocol's own
// definition of a misbehaving client), and a transport send failure (there is
// no channel left to answer on, so the session is already over).

/// Extract a notification's params, or drop the notification with a trace and
/// answer `None`.
///
/// The `Drop` half of the notification policy above, in one place: every
/// notification arm whose payload must parse goes through this, so "a malformed
/// payload is dropped" is one decision instead of four.
fn notification_params<P: serde::de::DeserializeOwned>(
    policy: &TracePolicy,
    notification: &lsp_server::Notification,
) -> Option<P> {
    match notification
        .clone()
        .extract::<P>(notification.method.as_str())
    {
        Ok(params) => Some(params),
        Err(_) => {
            trace(
                policy,
                format!(
                    "dropped {}: the params did not parse, so nothing was applied and the client \
                     can re-send them",
                    notification.method
                ),
            );
            None
        }
    }
}

/// The trace one client text past the per-file input limit is refused with.
///
/// The `method` and `uri` are the notification and the document, `bytes` the
/// observed size (the whole text for a `didOpen`; for a `didChange` the text
/// the batch would have had to hold — its result, or the running text a change
/// left when the batch was refused at the change after it), `consequence` what
/// the refusal did to the server's state
/// and `restores` what
/// the client can send to repair the divergence. They differ between the arms
/// because the two refusals leave the server in different states: a refused
/// `didChange` leaves the document open on the text the server could vouch
/// for, so its `restores` is the open-state [`recovery_advice`] — the same
/// string the other open-state refusals use — while a refused `didOpen` opened
/// nothing and only a `didOpen` of a text within the limit can open it (a
/// `didChange` for a document the server does not have open is the `NotOpen`
/// rejection, not this one), so that arm states the not-open recovery in the
/// same vocabulary. Four sites can carry a mark — [`ServerState::desynchronise`]
/// and [`ServerState::refuse_oversized_text`] from either oversized arm — and
/// each of the four phrases the recovery its own state admits.
fn oversized_text_refusal(
    method: &str,
    uri: &str,
    version: i32,
    bytes: u64,
    consequence: &str,
    restores: &str,
) -> String {
    format!(
        "refused {method} for {uri} at version {version}: the text is {bytes} bytes, past the \
         {MAX_INPUT_FILE_BYTES}-byte per-file input limit every input is held to, so the server \
         will not hold it; {consequence}, and the document is desynchronised — the server's text \
         for it is not the client's, and its changes and saves are refused until {restores}"
    )
}

/// The trace one **clamped** position is reported with.
///
/// LSP 3.17 defines exactly one out-of-range position shape, and defines it as
/// a clamp: `Position.character` — "If the character value is greater than the
/// line length it defaults back to the line length." A change that spells a
/// line's end leniently (`character == line_length + 1`, the terminator
/// counted) is therefore a position the specification *defines*, computed
/// against the text the server holds: the change is applied at the line's end
/// and the URI is **not** desynchronised.
///
/// What it must not be is *silent*. W5-F1's defect was a clamp nothing
/// reported — the edit landed at a byte the client never named and the client
/// was told nothing — so every clamp is a session trace line naming the
/// position the client sent and the line's length it defaulted back to (that
/// length *is* where the edit landed, in the protocol's own unit). This is the
/// same channel policy as every other trace ([`trace`]), so `off` silences it;
/// no second mechanism, and the message is bounded like every trace
/// ([`bounded_trace_text`]).
fn clamped_position_trace(uri: &str, version: i32, clamped: &ClampedPosition) -> String {
    let position = &clamped.named;
    format!(
        "clamped textDocument/didChange for {uri} at version {version}: the position (line {}, \
         character {}) is past the end of that line, which is {} UTF-16 code units long, so the \
         change was applied at the line's end — LSP 3.17 defines a character past the line length \
         as defaulting back to it, so the document is still synchronised",
        position.line, position.character, clamped.line_length
    )
}

/// Tell the client about a notification the session could not honour.
///
/// A notification error has no response, so this is the whole of what the
/// server can say: a trace line, which every client logs. The *channel* and
/// whether it is sent at all are the session trace policy's decision
/// ([`TracePolicy`](super::trace_policy::TracePolicy)): `$/setTrace` may move
/// it to `$/logTrace` or turn it off. A notification error is not a protocol
/// error response, so `off` silences it like every other trace; error
/// responses and `window/showMessage` remain outside the policy.
///
/// The line is sent through the connection's sender, i.e. through the
/// transport's writer and its framing: this is a message, not a write to
/// stdout.
///
/// The message is bounded before it is sent ([`bounded_trace_text`]): every
/// part of a trace can be derived from what a client sent — a URI, a file name,
/// an import specifier that became a path, a provider's own error message —
/// and a log line is not a report. Without the bound a single oversized source
/// file could put the better part of a hundred megabytes into one line that
/// the client then has to receive.
fn trace(policy: &TracePolicy, message: String) {
    policy.emit(lsp_types::MessageType::WARNING, message);
}

/// The refresh-reason observation's one line.
///
/// [`trace`] reports something the session had to say; the observation is a
/// reading an operator asked for, so it goes out at `LOG` — the same severity
/// the memory-statistics summary uses — through the session's trace policy.
fn log_observation(policy: &TracePolicy, message: String) {
    policy.emit(lsp_types::MessageType::LOG, message);
}

/// The one notice a truncated inlay-hint answer sends.
///
/// `InlayHint[]` cannot say "there are more", so the server says it once, in a
/// constant message that carries no client data: the bound, what it means, and
/// what the user can do about it.
const INLAY_HINT_TRUNCATION_NOTICE: &str = "inlay hints truncated: this range has more hints than the 128 the server returns; narrow the range to see the rest.";
/// How many characters one *named item* inside a trace may carry.
///
/// A load's gap trace names up to [`TRACED_GAP_PATHS`] failures, each an
/// `InputError` whose path can be an import specifier's length. Bounding each
/// item below [`TRACE_CHARACTER_LIMIT`] is what keeps every named item visible
/// inside the whole-message bound, instead of one enormous path consuming the
/// budget and hiding the others.
const TRACE_ITEM_CHARACTER_LIMIT: usize = 240;

/// How many refused paths one [`trace_load_gaps`] warning names before it
/// summarises the rest: a load can refuse arbitrarily many paths (a burst of
/// watched-file events, a project full of unreadable files), and a log line is
/// not a report — the counts and the first few paths are what a reader needs to
/// find the rest.
const TRACED_GAP_PATHS: usize = 3;

/// How many clamped positions one notification reports **individually** before
/// it summarises the rest.
///
/// [`ClampedPosition`] entries come one per clamped end of a change, and a
/// `didChange` carries an unbounded number of changes, so the *count* of traces
/// a single notification emits is client-controlled even though each trace is
/// length-bounded ([`bounded_trace_text`]). A log line is not a report: the
/// first few clamps are what a reader acts on, and the rest are summarised with
/// their count — the same shape [`TRACED_GAP_PATHS`] gives a load's refused
/// paths. Reporting nothing for the extras would make "every clamp is
/// observable" false; reporting all of them lets a large batch amplify itself
/// into log output.
const TRACED_CLAMPED_POSITIONS: usize = 4;

/// One load failure rendered for the client trace: path category, never a path
/// or file name.
///
/// A project-relative path can still name a file under a server-configured
/// root the client never sent, so the client trace keeps only whether it is a
/// project file and why it failed. The operator's report (and the server's own
/// stderr) keeps the full path.
fn input_error_for_trace(root: &Path, path: &Path, error: &InputError) -> String {
    let location = if path.starts_with(root) {
        "a project file"
    } else {
        "a path outside the project"
    };
    match error {
        InputError::NotFound { .. } => format!("{location} (not found)"),
        // The reason is server-authored (an OS error, the size limit, a
        // manifest parse failure) and does not carry the path.
        InputError::Unreadable { message, .. } => format!("{location} ({message})"),
        InputError::InvalidManifest { reason, .. } => {
            format!("{location} (invalid manifest: {reason})")
        }
    }
}

/// Tell the client what an input observation could not read, and why.
///
/// A refused read is the loader's `LoadReport::failures` — the crate's channel
/// for "the walk needed this path and could not read it" — and that report is
/// returned to whoever ran the load. On the server two of the three load routes
/// drop it (the initialization preload and the watched-file batch: nothing
/// answers with it), and the third answers with counts alone
/// (`arkts/reloadProject`), so without this the *reason* a file was refused —
/// a size past the per-file input limit, a permission, an unreadable
/// directory — would exist only inside the load that hit it. This is the same
/// channel policy and the same argument as the dropped-notification trace above:
/// a session trace warning, fire-and-forget, through the policy's sender.
///
/// It fires once per load observation that has something to say, and says
/// nothing at all for a load that read everything it needed. An oversized file
/// appears here as its [`InputError`](crate::base_db::InputError) message, so
/// the two numbers an operator needs — the file's size and the limit — are in
/// the line.
///
/// Both the **count** of named paths ([`TRACED_GAP_PATHS`]) and the **length**
/// of each name ([`TRACE_ITEM_CHARACTER_LIMIT`]) are bounded: a failure's path
/// is an attacker-controlled import specifier at worst, so a count bound alone
/// would let one name carry as much text as a source file can hold. Each
/// truncated name carries its elided count, and so does the whole message
/// ([`bounded_trace_text`]).
fn trace_load_gaps(policy: &TracePolicy, subject: &str, root: &Path, report: &LoadReport) {
    if report.failures.is_empty() && !report.truncated && !report.ambient_incomplete {
        return;
    }
    let mut causes: Vec<String> = Vec::new();
    if report.truncated {
        causes.push(
            "the read budget was exhausted, so the walk stopped at a prefix of the imports it \
             needed"
                .to_string(),
        );
    }
    if report.ambient_incomplete {
        // The ambient surface is the *other* completeness axis: the project
        // closure can be whole while an SDK name still has no answer because a
        // declaration file was unreadable, an area unlistable, or a bound cut
        // the batch. The unmatched names are the bounded, deterministic trace
        // (the loader caps them), and each is named on its own before the whole
        // message is bounded, exactly like a failure path.
        let named: Vec<String> = report
            .ambient_unmatched
            .iter()
            .take(TRACED_GAP_PATHS)
            .map(|name| bounded_trace_text(name, TRACE_ITEM_CHARACTER_LIMIT))
            .collect();
        let remaining = report.ambient_unmatched.len().saturating_sub(named.len());
        let more = if remaining == 0 {
            String::new()
        } else {
            format!(" (and {remaining} more)")
        };
        let names = if named.is_empty() {
            String::new()
        } else {
            format!("; unresolved ambient name(s): {}{more}", named.join("; "))
        };
        causes.push(format!(
            "the SDK's ambient declaration surface was not completely observed, so a name that \
             resolves to nothing may be unknown rather than absent{names}"
        ));
    }
    if !report.failures.is_empty() {
        let named: Vec<String> = report
            .failures
            .iter()
            .take(TRACED_GAP_PATHS)
            // Each item is bounded on its own before the whole message is
            // (see `TRACE_ITEM_CHARACTER_LIMIT` and `bounded_trace_text`): a
            // failure's path derives from an import specifier, which a source
            // file within the cap can carry tens of megabytes of, and three of
            // those in one message is exactly the unbounded echo the
            // whole-message bound must not have to be the only defence for.
            .map(|(path, error)| {
                bounded_trace_text(
                    &input_error_for_trace(root, path, error),
                    TRACE_ITEM_CHARACTER_LIMIT,
                )
            })
            .collect();
        let remaining = report.failures.len() - named.len();
        let more = if remaining == 0 {
            String::new()
        } else {
            format!(" (and {remaining} more)")
        };
        causes.push(format!(
            "{} path(s) could not be read: {}{more}",
            report.failures.len(),
            named.join("; ")
        ));
    }
    trace(
        policy,
        format!(
            "{subject} published a prefix of the inputs it needed: {}",
            causes.join("; ")
        ),
    );
}

/// Whether a change batch carries the whole document, which is what makes it
/// able to re-establish agreement with a desynchronised one: a full replacement
/// has no base text to be computed against, so a batch containing one ends with
/// the client's text whatever the server held before (the replacement discards
/// everything the changes before it did).
///
/// An incremental change cannot: it is a delta against a text, and against the
/// wrong text it is a delta in the wrong place.
fn carries_whole_document(changes: &[lsp_types::TextDocumentContentChangeEvent]) -> bool {
    changes.iter().any(|change| change.range.is_none())
}

/// What the client can send to end a desynchronisation, phrased for the state
/// the server is actually in.
///
/// The recoveries are not interchangeable, and the difference is the difference
/// between `didOpen` and `didChange`: a `didOpen` **opens** a document the
/// server has nothing for, while a change — even one whose batch carries a full
/// replacement — is applied to an open document and answers `NotOpen` otherwise
/// (`AnalysisHost::change`). A mark can be set while nothing is open: the
/// refused-`didOpen` case in the `didOpen` arm opens nothing and marks the URI,
/// and a `didSave` for it, or the next incremental `didChange`, is then refused
/// by the gates below. Telling that client a full-document change works costs it
/// a round trip and a second refusal to learn what the first message could have
/// said, so each refusal names the recovery its own state admits: `open` is
/// whether the server has an overlay for the URI ([`AnalysisHost::document`]).
///
/// The open-state advice leads with the route a conforming client actually has.
/// The server advertises `TextDocumentSyncKind::INCREMENTAL` ("After that only
/// incremental updates to the document are sent"), so a client is not expected
/// to send a full replacement — and one that already has the buffer open is not
/// expected to re-send a `didOpen` either. `didClose` + `didOpen` is the pair
/// every client can send, and the close arm ends the divergence
/// ([`ServerState::synchronised`]); the full replacement is named second because
/// it does work when sent (a client that syncs fully, a test), not because the
/// protocol asks for it.
fn recovery_advice(open: bool) -> &'static str {
    if open {
        "a textDocument/didClose followed by a textDocument/didOpen of a text within the limit \
         re-establishes it — the route an incremental client has, which is the sync kind this \
         server advertises — as does a change carrying the whole document (a full replacement) \
         within the limit"
    } else {
        "the server has nothing open for it, so only a textDocument/didOpen of a text within the \
         limit can open it — a change of any shape is refused as one the server has no document \
         for"
    }
}

/// Whether `message` is a `workspace/didChangeWatchedFiles` notification.
fn is_watched_files_notification(message: &Message) -> bool {
    matches!(
        message,
        Message::Notification(notification)
            if notification.method == super::watcher::DID_CHANGE_WATCHED_FILES
    )
}

/// The events of one `workspace/didChangeWatchedFiles` notification, with the
/// drop of any non-`file:` URI made visible.
///
/// An event that names no workspace path (a non-`file:` URI) is not an
/// observation this server can make; the watcher mapping drops it deliberately,
/// and this is where the drop becomes a trace rather than a silence.
fn watched_notification_changes(
    policy: &TracePolicy,
    notification: &lsp_server::Notification,
) -> Vec<WatchedChange> {
    let Some(params) =
        notification_params::<lsp_types::DidChangeWatchedFilesParams>(policy, notification)
    else {
        return Vec::new();
    };
    let events = params.changes.len();
    let changes = super::watcher::watched_changes(&params);
    if changes.len() != events {
        trace(
            policy,
            format!(
                "dropped {} of {events} workspace/didChangeWatchedFiles events: their URIs name \
                 no file in this workspace",
                events - changes.len()
            ),
        );
    }
    changes
}

/// Handle one message; returns `true` when the loop should exit.
///
/// `workspace/didChangeWatchedFiles` never reaches this function: the loop
/// enqueues it into the [`WatchBatcher`] and applies the flushes the policy
/// decides ([`ServerState::enqueue_watched`]).
fn handle_message(
    connection: &Connection,
    state: &mut ServerState,
    cancels: &Cancellation,
    pool: &TaskPool,
    handlers: &[Box<dyn RequestHandler>],
    message: Message,
    claim: &mut Option<AnswerClaim>,
) -> anyhow::Result<bool> {
    // **any** inbound message that reaches here advances an
    // in-flight project build by at most `build_steps_per_request` steps —
    // requests and notifications alike. For a request that is the bounded
    // *wait* a whole-project answer performs before it is refused as not-ready;
    // for a notification it is what keeps the build moving for a client that is
    // only sending edits. A test that pumps the build with notifications relies
    // on this half (see `arkts-lsp-test-support::protocol::await_preload`).
    //
    // This is *not* the only thing that advances a build. A client that sends
    // nothing at all is covered by the message loop's own build tick
    // (`advance_project_build_tick`), and neither path covers the
    // `workspace/didChangeWatchedFiles` branch, which the loop answers without
    // ever calling this function — the tick is decided at the top of the loop
    // for exactly that reason.
    if state.project.host.build_in_flight() {
        state.advance_project_build(connection);
    }
    match message {
        Message::Request(request) => {
            // Every request the loop dispatches arrives with its claim already
            // registered, so the session can answer it if the step that owed it
            // never got that far.
            // The session-level answers below need the claim itself; the
            // handler context needs the **slot**, because a handler that defers
            // the request moves the claim into the deferred queue.
            let session_claim = registered_claim(claim);
            // The arming request for the panic boundary's injected failures.
            // It is handled here, ahead of the handler table, so it is not a
            // capability: a production build has neither the method nor this
            // arm (see `fault`).
            #[cfg(test)]
            if request.method == ARM_FAULT_METHOD {
                return arm_fault(connection, state, request);
            }
            #[cfg(test)]
            if request.method == TEST_STATE_OWNER_STALLS_METHOD {
                return report_state_owner_stalls(connection, state, request);
            }
            #[cfg(test)]
            if request.method == TEST_SYMBOL_PREWARM_METHOD {
                return report_symbol_catalog_prewarm(connection, state, request);
            }
            #[cfg(test)]
            if request.method == TEST_REFRESH_BUDGET_METHOD {
                return arm_refresh_budget(connection, state, request);
            }
            #[cfg(test)]
            if request.method == TORN_PUBLICATION_METHOD {
                state.project.host.inject_publication_failure();
                return answer_for_session(connection, session_claim, |id| {
                    Response::new_ok(id.clone(), serde_json::Value::Null)
                })
                .map(|()| false);
            }
            if request.method == RELOAD_PROJECT_METHOD {
                // The deprecated alias carries the owner hint directly (not in
                // `executeCommand`'s `arguments` array); it accepts the same
                // optional `uri` and therefore resumes a paused root too.
                let uri = request
                    .params
                    .get("uri")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                begin_reload(connection, state, session_claim, uri.as_deref())?;
                return Ok(false);
            }
            if request.method == "arkts/workspaceStatus" {
                let status = state.workspace_status();
                return answer_for_session(connection, session_claim, |id| {
                    Response::new_ok(id.clone(), status)
                })
                .map(|()| false);
            }
            if request.method == RUNTIME_STATS_METHOD {
                let outcome = state.runtime_stats_response(pool, Some(request.params.clone()));
                return answer_for_session(connection, session_claim, |id| match outcome {
                    Ok(value) => Response::new_ok(id.clone(), value),
                    Err(message) => error_response(id.clone(), ErrorCode::InvalidParams, message),
                })
                .map(|()| false);
            }
            let Some(handler) = handlers
                .iter()
                .find(|handler| request.method == handler.method())
            else {
                answer_for_session(connection, session_claim, |id| {
                    error_response(
                        id.clone(),
                        ErrorCode::MethodNotFound,
                        format!("method not found: {}", request.method),
                    )
                })?;
                return Ok(false);
            };
            // W5-F7: a document-scoped request for a URI whose overlay is known
            // not to be the client's text is refused, not answered from the
            // last text the server could vouch for. The divergence is *known*
            // (the notification policy above records it), so an answer
            // presenting that text as authoritative is the one thing this
            // server must not do — the same reason the answer is refused, not
            // computed, when the snapshot moved under a pooled request. The
            // error code is the server's existing "the content moved under
            // you" (`ContentModified`, the same one `pooled_fallible_response`
            // uses), the refusal names the method and the URI, and the advice is
            // the state's recovery (`recovery_advice`). A request that names no
            // document (`workspace/diagnostic`, `completionItem/resolve`) is
            // not gated: it does not present a text for one URI.
            if let Some(uri) = handler.document_uri(&request)
                && state.is_desynchronised(&uri)
            {
                let advice = recovery_advice(state.project.host.document(&uri).is_some());
                answer_for_session(connection, session_claim, |id| {
                    error_response(
                        id.clone(),
                        ErrorCode::ContentModified,
                        format!(
                            "refused {} for {uri}: the document is desynchronised, so an answer \
                             computed from the server's text would present a document the client \
                             did not send as its own; {advice}",
                            request.method
                        ),
                    )
                })?;
                return Ok(false);
            }
            // a request that arrives while the project file table is
            // still being built **waits** for the build rather than reading a
            // half-observed table. That bounded wait already ran at the top of
            // this function, for every message; a build that is over (failed or
            // cancelled) is not advanced at all — `whole_project_refusal` is
            // what handles those, at the capability level.
            let mut ctx = RequestContext {
                connection,
                state,
                cancels,
                pool,
                claim,
            };
            handler.handle(&mut ctx, request)
        }
        Message::Notification(notification) => match notification.method.as_str() {
            "exit" => {
                // The session is ending: report the pool's budgets and the
                // shape it actually reached (, acceptance criterion
                // 5). One bounded line, on the same channel every other trace
                // uses, so a baseline can be read out of a real session's log
                // rather than only out of the hermetic saturation test.
                report_pool_budget(&state.trace, pool);
                Ok(true)
            }
            "initialized" => Ok(false),
            "textDocument/didOpen" => {
                let Some(params) = notification_params::<lsp_types::DidOpenTextDocumentParams>(
                    &state.trace,
                    &notification,
                ) else {
                    return Ok(false);
                };
                let uri = params.text_document.uri.to_string();
                let version = params.text_document.version;
                // The overlay is text this server holds and publishes as an
                // input (on save, and by the published-inputs view), so it is
                // held to the limit every input is read under. A text past it
                // is refused before a document is built: this is the one place
                // a client's whole buffer enters, and the transport that
                // materialised the frame has no size limit of its own to lean
                // on (`lsp_server` resizes to the client's `Content-Length`).
                if !within_input_limit(params.text_document.text.len() as u64) {
                    let message = oversized_text_refusal(
                        "textDocument/didOpen",
                        &uri,
                        version,
                        params.text_document.text.len() as u64,
                        "nothing was opened",
                        "a textDocument/didOpen of a text within the limit opens it",
                    );
                    state.refuse_oversized_text(&uri, message);
                    return Ok(false);
                }
                let doc = Document::from_lsp(
                    uri,
                    &params.text_document.language_id,
                    version,
                    params.text_document.text,
                );
                let uri = doc.uri().to_string();
                if let Err(error) = state.ensure_active_sdk() {
                    state
                        .trace
                        .emit_user_error(format!("the document was not opened because {error}"));
                    return Ok(false);
                }
                if let Err(error) = state.project.host.preflight_document_retirement(&uri) {
                    state.trace.emit_user_error(format!(
                        "the document was not opened because {error}; no overlay or private-input \
                         charge changed"
                    ));
                    return Ok(false);
                }
                // The overlay is the only change for a file the preload
                // already published; a buffer no load ever read is read once
                // first so its imports join the graph.
                if let Err(error) = state
                    .project
                    .private_inputs
                    .admit(&private_inputs::uri_key(&uri), doc.file_text())
                {
                    state.project.desynchronised.insert(uri.clone());
                    state.trace.emit_user_error(error.to_string());
                    return Ok(false);
                }
                if let Err(error) = state.project.host.try_open_document(doc) {
                    state
                        .project
                        .private_inputs
                        .remove(&private_inputs::uri_key(&uri));
                    state.trace.emit_user_error(format!(
                        "the document was not opened because {error}; its private-input charge \
                         was rolled back"
                    ));
                    return Ok(false);
                }
                // A `didOpen` carries the whole document, so it is the
                // resynchronisation as well as the open: whatever the server
                // thought it had for this URI is replaced by the client's text
                // at the client's version.
                state.synchronised(
                    &uri,
                    "the client sent the whole document (textDocument/didOpen)",
                );
                state.publish_input_commit(connection, RefreshSource::DocumentEdit);
                Ok(false)
            }
            "textDocument/didChange" => {
                let Some(params) = notification_params::<lsp_types::DidChangeTextDocumentParams>(
                    &state.trace,
                    &notification,
                ) else {
                    return Ok(false);
                };
                let uri = params.text_document.uri.to_string();
                let version = params.text_document.version;
                if state.is_desynchronised(&uri) && !carries_whole_document(&params.content_changes)
                {
                    // The overlay is known not to be the client's text, and an
                    // incremental change is a delta against that text: applying
                    // it would compound one divergence into another. The
                    // document is left exactly as it is until the client sends
                    // the whole of it (`ServerState::desynchronise`). Which
                    // message can do that depends on whether a document is open
                    // at all (a refused `didOpen` opened nothing), so the
                    // advice is the state's (`recovery_advice`).
                    let advice = recovery_advice(state.project.host.document(&uri).is_some());
                    state.trace.emit_user_error(format!(
                        "refused textDocument/didChange for {uri} at version {version}: the \
                         document is desynchronised, so an incremental change has no text to \
                         apply to; {advice}"
                    ));
                    return Ok(false);
                }
                let inputs = state.project.private_inputs.clone();
                match state.project.host.change_with_admission(
                    &uri,
                    version,
                    &params.content_changes,
                    |doc| {
                        inputs
                            .admit(&private_inputs::uri_key(&uri), doc.file_text())
                            .map_err(|error| EditError::AdmissionRefused {
                                reason: error.to_string(),
                            })
                    },
                ) {
                    Ok(outcome) => {
                        // A position the specification defines as a clamp was
                        // applied at the line's end: the batch is the client's
                        // (see `clamped_position_trace`), and the clamp is
                        // reported rather than silent — but the URI is *not*
                        // marked, so nothing here desynchronises.
                        //
                        // The **count** of traces is bounded, not just the
                        // length of each one: one `didChange` carries an
                        // unbounded number of changes and each clamped end is
                        // one entry, so an uncapped loop lets a client turn a
                        // large batch into as many log lines
                        // ([`TRACED_CLAMPED_POSITIONS`]). The first few are
                        // named individually and the rest are summarised, so
                        // "every clamp is reported" stays true without a log
                        // line per position.
                        let named = outcome.clamped.len().min(TRACED_CLAMPED_POSITIONS);
                        for clamped in &outcome.clamped[..named] {
                            trace(&state.trace, clamped_position_trace(&uri, version, clamped));
                        }
                        if let Some(remaining) =
                            outcome.clamped.len().checked_sub(TRACED_CLAMPED_POSITIONS)
                            && remaining > 0
                        {
                            trace(
                                &state.trace,
                                format!(
                                    "clamped {remaining} further position(s) in \
                                     textDocument/didChange for {uri} at version {version}: the \
                                     first {TRACED_CLAMPED_POSITIONS} are reported individually, \
                                     and the document is still synchronised"
                                ),
                            );
                        }
                        // Only reachable with the mark still set when the batch
                        // carried a whole document (an incremental one was
                        // refused above), which is exactly what `synchronised`
                        // reports.
                        state.synchronised(&uri, "the client sent the whole document");
                        // the generation this edit produced has no
                        // semantic-token answer yet, so it cannot be a delta
                        // base; the immediately previous generation is kept
                        // for the client's next `full/delta`.
                        if let Ok(mut cache) = state.project.semantic_tokens.lock() {
                            cache.invalidate_superseded(&uri, version);
                        }
                        state.publish_input_commit(connection, RefreshSource::DocumentEdit);
                    }
                    // The three rejections are three different statements,
                    // and the session answers each with what it actually knows
                    // (the notification policy above has the arguments). Each
                    // drops an edit the client believed was sent, and a
                    // notification has no protocol error response, so these are
                    // necessary user errors, not trace: `off` must not hide
                    // them.
                    Err(EditError::NotOpen { .. }) => state.trace.emit_user_error(format!(
                        "dropped textDocument/didChange for {uri} at version {version}: the \
                         server has no open document for it, so there is nothing to apply the \
                         change to; a textDocument/didOpen is what opens it"
                    )),
                    Err(EditError::VersionTooOld { current, .. }) => {
                        // The wording depends on the batch's shape: an
                        // incremental change at the server's version is a
                        // re-delivery, while a **whole-document** batch at that
                        // version is a client trying to resynchronise, and the
                        // advice must say the version has to be strictly
                        // greater (W5-F3). Both are drops: nothing is marked.
                        let diagnosis = if carries_whole_document(&params.content_changes) {
                            format!(
                                "this batch carried the whole document, so it was a \
                                 resynchronisation attempt that the version gate refused before \
                                 it could apply — re-sending it at a version greater than \
                                 {current} applies it"
                            )
                        } else {
                            "an incremental change at this version is a re-delivery the server \
                             has moved past"
                                .to_string()
                        };
                        state.trace.emit_user_error(format!(
                            "dropped textDocument/didChange for {uri} at version {version}: \
                             the open document is already at version {current}, and every \
                             change must carry a version strictly greater than the \
                             document's, so nothing is changed; {diagnosis}"
                        ));
                    }
                    // A text the batch would have had to hold is past the
                    // per-file input limit: the text a change was mapped into,
                    // the text the batch's changes pass through, or the text
                    // they leave (`Document::apply_changes`; a single oversized
                    // change is refused before it is even copied). Nothing
                    // applied, and the client's buffer is bigger than the
                    // server will ever hold, so the document is desynchronised
                    // exactly like an unapplicable edit: an incremental change
                    // computed against it must not be applied to the text the
                    // server kept.
                    Err(EditError::TooLarge { bytes }) => {
                        // The document is open here — `AnalysisHost::change`
                        // answers `NotOpen` before any cap check — so the
                        // recovery is the open-state one, and it is the *same*
                        // string the mark-setting refusals use
                        // ([`recovery_advice`]): one phrasing for one state, so
                        // the four messages that can carry a mark cannot drift
                        // apart.
                        let message = oversized_text_refusal(
                            "textDocument/didChange",
                            &uri,
                            version,
                            bytes,
                            "none of the batch was applied",
                            recovery_advice(true),
                        );
                        state.refuse_oversized_text(&uri, message);
                    }
                    Err(
                        error @ (EditError::InvalidUtf16Position { .. }
                        | EditError::AdmissionRefused { .. }),
                    ) => {
                        state.desynchronise(&uri, version, &error);
                    }
                    Err(EditError::TransientRefused { reason }) => {
                        state.trace.emit_user_error(format!(
                            "dropped textDocument/didChange for {uri} at version {version}: \
                             retirement admission refused the edit before any state changed \
                             ({reason}); the overlay remains synchronised"
                        ));
                    }
                }
                Ok(false)
            }
            "textDocument/didSave" => {
                let Some(params) = notification_params::<lsp_types::DidSaveTextDocumentParams>(
                    &state.trace,
                    &notification,
                ) else {
                    return Ok(false);
                };
                let uri = params.text_document.uri.to_string();
                if state.is_desynchronised(&uri) {
                    // Publishing the overlay as the file's text on a save would
                    // write a text the server knows is not the client's into the
                    // input database, where it would outlive the overlay (a
                    // later `didClose` falls back to it). The recovery this
                    // names is the state's, like the change gate's above: a
                    // refused `didOpen` leaves nothing open, and a save is no
                    // more able to open it than a change is.
                    let advice = recovery_advice(state.project.host.document(&uri).is_some());
                    state.trace.emit_user_error(format!(
                        "refused textDocument/didSave for {uri}: the document is \
                         desynchronised, so the server will not publish its text as the \
                         file's; {advice}"
                    ));
                    return Ok(false);
                }
                // The buffer and the file now agree: republish the saved text
                // so a later didClose falls back to what was saved. A save for
                // a URI the server has nothing open for has no overlay to
                // publish: it is a no-op, and it is reported as one so "every
                // drop is observable" is literal (W5-F4).
                match state.project.host.try_save(&uri) {
                    SaveOutcome::Saved => {
                        state.publish_input_commit(connection, RefreshSource::DocumentEdit);
                    }
                    SaveOutcome::NotOpen => {
                        trace(
                            &state.trace,
                            format!(
                                "dropped textDocument/didSave for {uri}: the server has no open \
                                 document for it, so there is no overlay to publish; nothing is \
                                 changed"
                            ),
                        );
                    }
                    SaveOutcome::Refused(error) => {
                        state.trace.emit_user_error(format!(
                            "dropped textDocument/didSave for {uri}: {error}; the saved fallback, \
                             private-input accounting and revision are unchanged"
                        ));
                    }
                }
                Ok(false)
            }
            "textDocument/didClose" => {
                let Some(params) = notification_params::<lsp_types::DidCloseTextDocumentParams>(
                    &state.trace,
                    &notification,
                ) else {
                    return Ok(false);
                };
                let uri = params.text_document.uri.to_string();
                // Dropping the overlay is the whole change: the file keeps its
                // published input (the disk text), so a closed file is still
                // parseable and still answers cross-file queries.
                match state.project.host.try_close(&uri) {
                    CloseOutcome::Closed => {
                        state
                            .project
                            .private_inputs
                            .remove(&private_inputs::uri_key(&uri));
                        // the document's lineage ends with the
                        // overlay, so no cached answer may base a later delta.
                        if let Ok(mut cache) = state.project.semantic_tokens.lock() {
                            cache.invalidate_uri(&uri);
                        }
                        state.synchronised(
                            &uri,
                            "the document was closed, so the overlay it disagreed about is gone",
                        );
                        state.publish_input_commit(connection, RefreshSource::DocumentEdit);
                    }
                    CloseOutcome::NotOpen => {
                        trace(
                            &state.trace,
                            format!(
                                "dropped textDocument/didClose for {uri}: the server has no open \
                                 document for it, so there is no overlay to drop; private-input \
                                 accounting and synchronisation state are unchanged"
                            ),
                        );
                    }
                    CloseOutcome::Refused(error) => {
                        state.trace.emit_user_error(format!(
                            "dropped textDocument/didClose for {uri}: {error}; the overlay, \
                             private-input accounting, synchronisation state and revision are \
                             unchanged"
                        ));
                    }
                }
                Ok(false)
            }
            // The client's standard trace-level notification. It
            // changes only the session's trace policy; an invalid value is
            // ignored with one bounded warning and leaves the current level in
            // force. Nothing about analysis state, diagnostics or error
            // responses depends on it.
            "$/setTrace" => {
                state.apply_trace_level(&notification.params);
                Ok(false)
            }
            "$/cancelRequest" => {
                if let Some(id) = cancelled_id(&Message::Notification(notification)) {
                    if let Some(key) = cancels.cancel(&id) {
                        // A job still in either queue is settled now, so its
                        // interactive slot is free for the next request
                        // instead of waiting for a worker; a job a worker
                        // already took reads the same token at its own
                        // checkpoint, and the pool never pre-empts it.
                        pool.cancel_queued(key);
                    }
                    // a request parked on a background preparation is
                    // answered here, promptly, rather than at the next build
                    // settle — it is no longer waiting for anything.
                    state.for_each_project(|state| {
                        state.cancel_deferred(connection, &id);
                        // An explicit reload whose build is still stepped is
                        // answered here like any other cancelled request. The
                        // already-started build keeps running — its publication
                        // is a state-owner transaction, not something a client
                        // can roll back — but the response slot is released.
                        state.cancel_pending_reload(connection, &id);
                    });
                    // a cancellation naming the pending refresh
                    // request is the client abstaining on purpose. The slot
                    // settles without a failure record, and a coalesced commit
                    // is owed its follow-up like any settlement; a cancel for
                    // any other id is the registry's business alone.
                    let now = state.now();
                    let settled = state.diagnostic_refresh.observe_cancel(&id, now);
                    state.dispatch_refresh_settled(connection, settled);
                }
                Ok(false)
            }
            // The test-only state-owner panic: a notification (no id, no
            // response) whose handler panics where the host is mutated, so a
            // test can pin that the session ends instead of serving on.
            #[cfg(test)]
            PANIC_NOTIFICATION_METHOD => panic!("state owner panic from the test"),
            _ => Ok(false),
        },
        // The one server-initiated request whose answer the session reads: the
        // dynamic watched-file registration. A refusal degrades to "no watcher"
        // with one bounded trace; a duplicate or late answer, and an answer for
        // any other request, are ignored. Nothing else here blocks on a
        // response.
        Message::Response(response) => {
            if let Some(refusal) = state.watcher_registration.observe(&response) {
                trace(&state.trace, refusal);
            }
            // the other server-initiated request whose answer the
            // session reads. A response naming the pending refresh settles the
            // slot — an error is recorded with one bounded trace, and a
            // coalesced commit earns exactly one follow-up either way. Every
            // other response (a duplicate, a late answer after the budget
            // released the slot, an unrelated id) is ignored, and nothing here
            // ever blocks waiting for an answer.
            let now = state.now();
            let settled = state.diagnostic_refresh.observe(&response, now);
            state.dispatch_refresh_settled(connection, settled);
            Ok(false)
        }
    }
}

/// The deprecated protocol-external request retained for clients built before
/// `workspace/executeCommand` carried the same action.
///
/// It is answered exactly like the standard command (one stepped reload, one
/// [`ReloadReport`]), so an older client keeps working; new clients discover
/// [`commands::RELOAD_PROJECT`] from `executeCommandProvider`. The migration is
/// documented in `docs/arkts-lsp-design.md`; remove this alias only after the
/// documented compatibility window.
const RELOAD_PROJECT_METHOD: &str = "arkts/reloadProject";

/// The explicit one-shot memory-statistics snapshot.
///
/// A request of its own rather than work added to another request's path: it
/// returns one [`crate::metrics::RuntimeStats`] document, performs no query and
/// changes no session state. Its optional params are
/// `{"level": "basic" | "detailed" | "deep"}`.
const RUNTIME_STATS_METHOD: &str = "arkts/runtimeStats";

/// The request that arms the panic boundary's next injected failure.
///
/// Test-only, and not a capability: it is answered by [`arm_fault`] before the
/// handler table is consulted, so it appears in neither the advertised set nor
/// the handler list, and the whole method is `#[cfg(test)]`. Its params are
/// `{"class": "...", "stage": "...", "message": "..."}` — the [`MessageClass`]
/// and [`fault::Stage`] names, and the panic payload the client should find in
/// the trace.
#[cfg(test)]
const ARM_FAULT_METHOD: &str = "test/armStateOwnerFault";

/// The request that reports the production stall detector's counters.
///
/// Test-only, not a capability, exactly like [`ARM_FAULT_METHOD`].
#[cfg(test)]
const TEST_STATE_OWNER_STALLS_METHOD: &str = "test/stateOwnerStalls";

/// The request that reports the session's background catalog preparation
///
/// Test-only, not a capability, exactly like [`TEST_STATE_OWNER_STALLS_METHOD`]:
/// the preparation is asynchronous, so a hermetic session test needs one
/// observation point instead of a sleep.
#[cfg(test)]
const TEST_SYMBOL_PREWARM_METHOD: &str = "test/symbolCatalogPrewarm";

/// Report what the session's background catalog preparation has done.
///
/// The values are the session's own counters, the cell's installed generation
/// and whether the build this session started has settled — everything a test
/// needs to pin "publication started the preparation, the request read it, no
/// second build ran".
#[cfg(test)]
fn report_symbol_catalog_prewarm(
    connection: &Connection,
    state: &mut ServerState,
    request: Request,
) -> anyhow::Result<bool> {
    let report = state.project.symbol_catalog_prewarm_report();
    connection
        .sender
        .send(Message::Response(Response::new_ok(request.id, report)))?;
    Ok(false)
}

/// The request that arms a torn publication inside the host itself.
///
/// Test-only, and the one fault that cannot be expressed as a stage on a state
/// owner step: a torn host is by definition one whose transaction did not
/// commit, and no loop-level stage can produce that — the host has to unwind
/// from **inside** its publication step, which is what
/// [`AnalysisHost::inject_publication_failure`] does.
#[cfg(test)]
const TORN_PUBLICATION_METHOD: &str = "test/tornPublication";

/// The request that replaces this session's refresh response budget.
///
/// Test-only, and not a capability, exactly like [`ARM_FAULT_METHOD`]: the
/// budget is the one production constant of the refresh scheduler that a
/// session-level test cannot reach otherwise. The timeout **state machine** is
/// pure over the injected tick and is pinned in `server::refresh`'s own unit
/// tests with a hand-advanced clock; what a unit test cannot pin is the loop
/// wiring — the receive deadline the scheduler arms and the release the loop
/// performs when it comes due. A 30-second production budget is not something
/// a hermetic protocol test may sleep through, so the test build arms a
/// millisecond one. Its params are `{"budgetMillis": <unsigned>}`.
#[cfg(test)]
const TEST_REFRESH_BUDGET_METHOD: &str = "test/setRefreshBudget";

/// Set the refresh response budget and acknowledge it.
///
/// Answering with the applied value is what makes the test deterministic: the
/// client knows the budget is in place before the commit that arms the
/// request the budget will expire.
#[cfg(test)]
fn arm_refresh_budget(
    connection: &Connection,
    state: &mut ServerState,
    request: Request,
) -> anyhow::Result<bool> {
    #[derive(serde::Deserialize)]
    struct BudgetParams {
        #[serde(rename = "budgetMillis")]
        budget_millis: u64,
    }
    let id = request.id.clone();
    let params: BudgetParams = match serde_json::from_value(request.params) {
        Ok(params) => params,
        Err(error) => {
            let _ = connection.sender.send(Message::Response(error_response(
                id,
                ErrorCode::InvalidParams,
                format!("invalid {TEST_REFRESH_BUDGET_METHOD} params: {error}"),
            )));
            return Ok(false);
        }
    };
    state.diagnostic_refresh.set_budget(params.budget_millis);
    connection.sender.send(Message::Response(Response::new_ok(
        id,
        serde_json::json!({"budgetMillis": params.budget_millis}),
    )))?;
    Ok(false)
}

/// Arm the boundary's next injected failure and acknowledge it.
///
/// Answering "armed" (rather than failing silently) is what makes the test's own
/// sequence deterministic: the client knows the arm is in place before it sends
/// the message meant to trip it, so a test cannot race its own fault. A refusal
/// answers the same error the request paths use for unreadable params, so a
/// typo in a test's class name is a visible failure rather than a fault that
/// never fires.
#[cfg(test)]
fn arm_fault(
    connection: &Connection,
    _state: &mut ServerState,
    request: Request,
) -> anyhow::Result<bool> {
    #[derive(serde::Deserialize)]
    struct ArmParams {
        class: String,
        stage: String,
        /// The panic payload. Unused when `delayMillis` arms a slow step.
        #[serde(default)]
        message: String,
        /// Arm a real CPU spin of this many milliseconds instead of a panic.
        #[serde(default, rename = "delayMillis")]
        delay_millis: Option<u64>,
        /// How many matching steps this fault fires on. One by default; more for
        /// the budget test, whose panics must be **consecutive** — and every
        /// message that reaches the loop resets that counter, so an arming
        /// request between them would break the run it is trying to build.
        #[serde(default = "one")]
        repeat: u32,
    }
    let id = request.id.clone();
    let refusal = |message: String| {
        let _ = connection.sender.send(Message::Response(error_response(
            id.clone(),
            ErrorCode::InvalidParams,
            message,
        )));
    };
    let params: ArmParams = match serde_json::from_value(request.params) {
        Ok(params) => params,
        Err(error) => {
            refusal(format!("invalid {ARM_FAULT_METHOD} params: {error}"));
            return Ok(false);
        }
    };
    let Some(class) = MessageClass::from_arm_name(&params.class) else {
        refusal(format!(
            "unknown state-owner message class: {}",
            params.class
        ));
        return Ok(false);
    };
    let Some(stage) = fault::Stage::from_arm_name(&params.stage) else {
        refusal(format!("unknown injected-failure stage: {}", params.stage));
        return Ok(false);
    };
    if let Some(delay_millis) = params.delay_millis {
        fault::arm_delay(
            class,
            stage,
            Duration::from_millis(delay_millis),
            params.repeat.max(1),
        );
    } else {
        fault::arm(class, stage, params.message, params.repeat.max(1));
    }
    connection.sender.send(Message::Response(Response::new_ok(
        id,
        serde_json::json!({
            "armed": class.arm_name(),
            "stage": stage.arm_name(),
            "repeat": params.repeat.max(1),
            "delayMillis": params.delay_millis,
        }),
    )))?;
    Ok(false)
}

/// Report the state-owner stall detector's counters (test seam).
///
/// Test-only and not a capability: the counters are production state, but a
/// client has no protocol for reading them; the detector's production output is
/// the bounded trace line a stall emits.
#[cfg(test)]
fn report_state_owner_stalls(
    connection: &Connection,
    state: &mut ServerState,
    request: Request,
) -> anyhow::Result<bool> {
    let (stalls, max_us) = state.state_owner_stall_counters();
    connection.sender.send(Message::Response(Response::new_ok(
        request.id,
        serde_json::json!({"stalls": stalls, "maxMicros": max_us}),
    )))?;
    Ok(false)
}

/// The arming request's default repeat count: one matching step.
#[cfg(test)]
fn one() -> u32 {
    1
}

/// The project model a resolved scope serves.
///
/// A detached scope yields the empty [`ProjectModel::detached`] model, which is
/// the honest description of a workspace whose manifest this session did not
/// find. The attached arm re-reads the manifests here — once per resolution,
/// never per query — and its manifest errors are the caller's to report.
fn project_for_scope(scope: &ProjectScope) -> anyhow::Result<ProjectModel> {
    match scope {
        ProjectScope::Attached { root, .. } => ProjectModel::discover_with_error(root),
        ProjectScope::Detached { root, .. } => Ok(ProjectModel::detached(root)),
    }
}

/// The workspace roots a client advertised, in LSP precedence order, with the
/// roots the command line established as the fallback.
///
/// The order is the protocol's: `workspaceFolders` first, then the deprecated
/// `rootUri`, then the even older `rootPath`, and only when a client advertised
/// none of them do the configured roots apply. A list that decodes to nothing —
/// every entry a non-`file:` URI — falls through to the next source rather than
/// leaving the session rootless, and the returned roots are normalized
/// ([`normalize_roots`]) so two spellings of one directory are one workspace.
// The two deprecated fields are read *because* they are deprecated: LSP 3.17
// still defines `rootUri`/`rootPath` as the pre-`workspaceFolders` way for a
// client to name its workspace, and the issue requires them to be honoured
// rather than ignored. The reason is pinned here so a future reader does not
// "fix" the warning by dropping a documented client shape.
#[expect(
    deprecated,
    reason = "`rootUri`/`rootPath` are the LSP 3.17 fallbacks the issue requires; \
              the client shapes are deprecated, not the support for them"
)]
fn resolve_workspace_roots(
    params: &lsp_types::InitializeParams,
    configured: &[PathBuf],
) -> (Vec<PathBuf>, WorkspaceSource) {
    let folders: Vec<PathBuf> = params
        .workspace_folders
        .as_ref()
        .map(|folders| {
            folders
                .iter()
                .filter_map(|folder| crate::text::uri_to_path(folder.uri.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !folders.is_empty() {
        return (normalize_roots(&folders), WorkspaceSource::WorkspaceFolders);
    }
    if let Some(path) = params
        .root_uri
        .as_ref()
        .and_then(|uri| crate::text::uri_to_path(uri.as_str()))
    {
        return (normalize_roots(&[path]), WorkspaceSource::RootUri);
    }
    if let Some(path) = params.root_path.as_deref().filter(|path| !path.is_empty()) {
        return (
            normalize_roots(&[PathBuf::from(path)]),
            WorkspaceSource::RootPath,
        );
    }
    (normalize_roots(configured), WorkspaceSource::Configured)
}

/// Tell the client what its session does *not* fully cover.
///
/// At most **one** session trace line per bounded fact, at `initialize`, and
/// only when the session's answer is actually bounded:
///
/// * a detached session explains what it serves instead, why, and how to
///   attach a project ([`ScopeReport::degrade_message`]); and
/// * an attached session whose discovery coverage is partial or truncated
///   explains that its workspace-wide answers cover the projects it knows
///   about, not the whole workspace ([`ScopeReport::coverage_message`]).
///
/// A complete, attached session says nothing. The full resolution report
/// (mode, workspace source, normalized search boundary, budgets, coverage and
/// the reason for it) is the *diagnostic* half and belongs with the other run
/// logs: `--verbose` prints it on stderr, where an operator is already looking,
/// and it is recorded in `docs/arkts-lsp-design.md` §11.6. Sending it on every
/// handshake would put a warning in the client's log for every healthy session.
fn report_discovery(policy: &TracePolicy, report: &ScopeReport) {
    // The root in these messages may be a server-configured `--project-path`
    // the client never sent in `initialize`; use the trace variants, which
    // replace the absolute root with a category, instead of echoing a path the
    // client does not hold.
    if let Some(degrade) = report.degrade_message_for_trace() {
        trace(policy, degrade);
    }
    if let Some(coverage) = report.coverage_message_for_trace() {
        trace(policy, coverage);
    }
}

/// The one thing an **attached** session that indexed no SDK package tells its
/// client after the handshake.
///
/// `--experimental` without a discoverable installation serves a project it
/// cannot resolve SDK-provided modules against: the SDK model indexed no
/// package, so an `@ohos.*`/`@kit.*` specifier has no declaration to answer
/// from and a `cannot resolve module` finding about one is missing context
/// rather than a fact about the project. Saying so once is the same honesty
/// `hapx check`'s `sdk_warnings` gives the batch command, and it is what keeps
/// the finding from reading as a statement about the code. A detached session
/// gets nothing extra: its own degrade notice already covers the missing
/// context, and its profile already suppresses the findings that need it.
fn report_missing_sdk(policy: &TracePolicy, sdk_available: bool) {
    if sdk_available {
        return;
    }
    trace(
        policy,
        "this session indexed no SDK package: SDK-provided modules and globals cannot be \
         resolved and the API-gated checks stay silent, so a `cannot resolve module` finding \
         for an SDK module is missing context rather than a fact about the project. Install or \
         select a DevEco/HarmonyOS toolchain (`hapx toolchain`) and restart the server for \
         complete project answers."
            .to_string(),
    );
}

/// The check profile this session publishes document diagnostics under
fn diagnostic_profile(scope: &ProjectScope) -> CheckProfile {
    if scope.is_attached() {
        CheckProfile::Full
    } else {
        CheckProfile::SyntaxOnly
    }
}

/// Answer the pending `initialize` request with an error response, then report
/// why the session cannot start.
///
/// The response is sent *before* the error leaves [`run`], so the client always
/// observes an answer to the request it is blocked on; the returned error then
/// stops the server, and `run`'s caller decides the process exit status. The
/// message is the diagnosis the client shows, so it names the project path or
/// manifest field at fault and carries nothing else from the server's
/// internals. Since a *missing* manifest is not an error (the
/// workspace is served detached); what still reaches here is a manifest that
/// exists and cannot be used, which answers `initialize failed: the project
/// manifest at <path> could not be used (<why>)`.
fn reject_initialize(
    connection: &Connection,
    id: RequestId,
    code: ErrorCode,
    message: String,
) -> anyhow::Result<()> {
    connection
        .sender
        .send(Message::Response(error_response(id, code, message.clone())))
        .map_err(|error| {
            anyhow::anyhow!("{message} (the initialize error response was not delivered: {error})")
        })?;
    Err(anyhow::anyhow!(message))
}

/// Server state tied to the main (state owner) thread.
/// What the state owner decided about one prepared capability's demand
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparationOutcome {
    /// Nothing is owed: the published table already proves the inputs, or the
    /// one attempt this revision gets has already run. The handler proceeds and
    /// the capability answers from what is published — with its own honest
    /// refusal when the table cannot prove completeness.
    Ready,
    /// A build is gathering the inputs, or already gathering them for an earlier
    /// waiter: the request is parked until the build settles. The kind is the
    /// build it waits for, so a build whose last waiter is cancelled can be
    /// stopped without touching another kind's waiters.
    Deferred(PreparationWait),
    /// Reclamation admission was unavailable before any provider read. The
    /// request gets one terminal refusal; the state owner starts no retry.
    Refused(GenerationPublishError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparationWait {
    Inputs(BuildKind),
    MemberCandidates,
}

/// The state owner's background-preparation bookkeeping.
#[derive(Default)]
struct Preparation {
    /// The build gathering the current generation's inputs, when one is running.
    running: Option<BackgroundBuild>,
    candidates: Option<CandidatePreparation>,
    candidate_attempt: Option<u64>,
    candidate_outcome: Option<CandidateSettlement>,
    /// Requests whose inputs a running build is gathering: the message to
    /// re-dispatch and the claim that still owns the answer.
    deferred: Vec<DeferredRequest>,
    /// Set when a build settles, so the loop releases the waiters on its next
    /// turn. A background build's publication and a stepped build's terminal
    /// step both set it.
    release: bool,
    /// The tick the loop next polls a running build on.
    poll: Option<WatchTick>,
    /// Background builds started, and requests deferred on them: measurement for
    /// the session's closing report, never an answer.
    builds: usize,
    deferrals: usize,
}

/// A watchdog for preparation waiting, in the session clock's milliseconds.
/// Expiry cancels speculative work and releases exact-fallback consumers.
const CANDIDATE_PREPARATION_WAIT_MS: WatchTick = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateSettlement {
    Prepared,
    Unavailable,
    CancelledOrStale,
    Evicted,
    WorkerFailed,
    TimedOut,
}

struct CandidatePreparation {
    completion: crossbeam_channel::Receiver<CandidateSettlement>,
    terminal: std::cell::Cell<Option<CandidateSettlement>>,
    cancellation: crate::cancel::CancelToken,
    deadline: WatchTick,
    autonomous: bool,
}

impl CandidatePreparation {
    fn settlement(&self, now: WatchTick) -> Option<CandidateSettlement> {
        if let Some(terminal) = self.terminal.get() {
            return Some(terminal);
        }
        let terminal = match self.completion.try_recv() {
            Ok(terminal) => Some(terminal),
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Some(CandidateSettlement::WorkerFailed)
            }
            Err(crossbeam_channel::TryRecvError::Empty) if now >= self.deadline => {
                Some(CandidateSettlement::TimedOut)
            }
            Err(crossbeam_channel::TryRecvError::Empty) => None,
        };
        self.terminal.set(terminal);
        terminal
    }
}

impl Drop for CandidatePreparation {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// One request waiting for a background build.
struct DeferredRequest {
    /// The message to re-dispatch: the same request, so the capability
    /// re-evaluates its own gate over the published generation and answers with
    /// the ordinary compute.
    message: Message,
    /// The claim the loop registered: the answer is still owed exactly once, and
    /// the cancellation entry stays live while the request waits.
    claim: AnswerClaim,
    /// The kind of build this request waits for, so a build whose last waiter is
    /// cancelled can be stopped without touching another kind's waiters.
    kind: PreparationWait,
}

/// The workspace completeness statements one session has already announced.
///
/// The report itself is pure over the snapshot, and a client may legally
/// re-pull the same degraded project as often as it likes — the reference
/// editor re-pulls roughly every couple of seconds while idle. The
/// announcement is therefore a **session** fact deduplicated across pulls
/// rather than a per-pull one: the client hears a given partial
/// scope once, hears it again when an axis changes, and hears it again after
/// the project recovered and degraded anew.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WorkspacePublication {
    /// The last **partial** completeness announced. `None` means nothing was
    /// announced yet, or the last report was whole.
    announced: Option<WorkspaceCompleteness>,
    /// The session revision the announcement was observed at. A pull computed
    /// from an older revision is a stale answer and may not speak for the
    /// session.
    revision: u64,
    /// The last non-stale pull's plan scope, as the runtime-statistics document
    /// reports it.
    ///
    /// It is recorded for **every** pull, including a whole-project one, so the
    /// statistics describe the last thing the session actually did rather than
    /// the last thing it complained about. `None` until a pull has been
    /// computed; the document then reports the fields unavailable instead of
    /// "0 of 0 targets checked".
    scope: Option<WorkspaceDiagnosticReading>,
}

impl WorkspacePublication {
    /// Whether this pull's completeness is a new fact the client must be told,
    /// recording it when it is.
    ///
    /// The key is the structured completeness, not the global revision and not
    /// the pull: an unrelated edit that leaves every axis identical announces
    /// nothing new, while a changed axis announces again. A whole-project
    /// report is the normal answer and clears the record, so a later
    /// degradation is announced instead of being suppressed by the earlier
    /// complete state.
    fn should_publish(&mut self, completeness: WorkspaceCompleteness, revision: u64) -> bool {
        if revision < self.revision {
            return false;
        }
        // every non-stale pull records its own scope, whether or
        // not its completeness is announced. A stale answer never speaks for
        // the session, exactly as it never announces one.
        self.scope = Some(WorkspaceDiagnosticReading {
            enumerated: completeness.enumerated,
            planned: completeness.planned,
            checked: completeness.checked,
            truncated: completeness.plan_truncated,
        });
        if completeness.is_complete() {
            self.announced = None;
            self.revision = revision;
            return false;
        }
        if self.announced == Some(completeness) {
            self.revision = revision;
            return false;
        }
        self.announced = Some(completeness);
        self.revision = revision;
        true
    }
}

struct ServerState {
    config: ServerConfig,
    /// The client-controlled trace policy (`$/setTrace`): the one place a
    /// session trace line's channel and verbosity are decided.
    trace: TracePolicy,
    /// How this session resolved its workspace into what it serves — the
    /// attached project, or a detached file service — and why.
    ///
    /// One report rather than three loose fields: the roots the resolution ran
    /// over, the source they came from and the outcome are one fact, and a
    /// reload must re-decide against exactly the roots the session started
    /// with. It is also the value the client is told about, so the log and the
    /// state can never disagree.
    discovery: ScopeReport,
    loader_io: Arc<dyn LoaderIo>,
    shared_inputs: Arc<crate::analysis::shared_inputs::SharedInputs>,
    shared_sdk: Arc<crate::analysis::shared_models::SharedSdkModels>,
    project: ProjectState,
    parked_projects: Vec<ProjectState>,
    /// Canonical identities of project roots the caller explicitly unloaded in
    /// this session, mapped to the spelling the slot reported.
    ///
    /// Presence suppresses automatic and file-driven loading of that root and
    /// of every file under it: an unload is a runtime pause, not a configuration
    /// change, and only an explicit `arkts.reloadProject` owner hint lifts it.
    /// The set holds identities, so two spellings of one root cannot leave a
    /// second, reloadable alias behind.
    paused_projects: std::collections::BTreeMap<PathBuf, PathBuf>,
    discovery_policy: crate::config::DiscoveryConfig,
    watch_policy: WatchPolicy,
    initializing_workspace: bool,
    raw_loader_io: Arc<dyn LoaderIo>,
    private_input_budget: Arc<private_inputs::Budget>,
    /// Exact-session derived caches shared by every project slot. Parse-cache
    /// wrappers stay project-owned so one project's parser identity cannot
    /// escape, while their budgets divide the same parse partition.
    semantic_cache: Arc<crate::analysis::semantic_cache::SemanticCache>,
    inference_memo: Arc<crate::analysis::inference_memo::InferenceMemo>,
    /// The clock the watcher policy reads. The policy itself is pure over the
    /// ticks this produces; a test injects a smaller policy and drives the
    /// same loop, so the debounce is never a wall-clock sleep in a test.
    clock: MonotonicClock,
    /// The one dynamic watched-file registration and what became of its
    /// response (see `super::watcher`): `NotRequested` for a client that did not
    /// advertise dynamic registration, `Pending` while the request is in
    /// flight, and a terminal `Registered`/`Unavailable` afterwards.
    watcher_registration: WatcherRegistration,
    /// How many build steps one request may advance before it is answered from
    /// whatever generation is published.
    ///
    /// A whole-project request that arrives while a build is running **waits**
    /// for the build instead of being refused (`Building` is deliberately not a
    /// refusal state — see [`whole_project_refusal`]). The wait is bounded: at
    /// most this many steps per request, so a request can never occupy the
    /// state-owner thread for an unbounded time. A build that is still running
    /// when the bound is spent is refused, not answered partially — the client
    /// retries, and the next request advances the build further.
    build_steps_per_request: usize,
    /// How long the message loop waits between the autonomous build steps it
    /// runs while a build is in flight.
    ///
    /// Expressed in the watcher's own [`WatchTick`] domain (milliseconds from
    /// the session origin) so the two deadlines the loop compares are
    /// comparable; [`build_deadline`](Self::build_deadline) is the arithmetic.
    build_tick: WatchTick,
    /// The coalesced `workspace/diagnostic/refresh` scheduler.
    ///
    /// One session-private state machine decides whether a published input
    /// commit earns a refresh request, whether a later commit coalesces into
    /// the one request in flight, and what an error response, a cancellation,
    /// an expired response budget or the shutdown does to the slot. The sends
    /// and the traces are here, at the commit sites and the loop; the module
    /// docs of [`super::refresh`] carry the contract.
    diagnostic_refresh: DiagnosticRefresh,
    /// The runtime memory-statistics sampler, when the session
    /// asked for sampling.
    ///
    /// `None` — the default, and the only state a session with
    /// [`Level::Off`](crate::metrics::Level::Off) ever has — means no worker
    /// thread, no queue, no sink and no timer: the sampler's whole machinery is
    /// absent rather than muted. When it is `Some`, the message loop hands it
    /// one collected document per interval and the explicit `arkts/runtimeStats`
    /// request can still take one on demand.
    metrics_sampler: Option<crate::metrics::sampler::Sampler>,
    /// The tick the next periodic sample runs on, armed lazily and only while a
    /// sampler exists. Cleared on each tick so the interval does not slide
    /// forward while messages arrive.
    metrics_deadline: Option<WatchTick>,
    /// The sampling interval in the watcher's millisecond tick domain.
    metrics_tick: WatchTick,
    /// The JSONL trace tap for per-request **stage** records:
    /// `prepare`, `enqueued`, `start`, `compute_end`, correlated by request id,
    /// method, revision and queue depth, so an offline report can attribute a
    /// server window to a phase instead of the whole session.
    ///
    /// Debug builds only, like the recorder behind it: `None` records nothing —
    /// a release session has no recorder at all, a debug session with
    /// `--no-lsp-trace` has none either, and an in-memory test connection never
    /// had one. The stage records join the wire records (the transport's own
    /// receive/write stamps) in the **same** JSONL sink — one trace per session,
    /// correlated by the envelope's session id — and are never written to the
    /// LSP stdout.
    #[cfg(debug_assertions)]
    stage_tap: Option<crate::trace::Tap>,
    /// Production per-method terminal counts. Always compiled; the
    /// connection's sender classifies each response through it.
    outcomes: Arc<super::outcomes::OutcomeMeter>,
    /// State-owner steps that exceeded [`STATE_OWNER_STALL_THRESHOLD`].
    ///
    /// The production detector for "interactive thread must not
    /// run a long computation": every step through [`state_owner_step`] is
    /// timed, and a stall increments this count, updates the maximum and emits
    /// one bounded trace line. Measurement only; nothing reads it to decide an
    /// answer.
    state_owner_stalls: u64,
    /// The slowest state-owner step seen, in microseconds.
    state_owner_stall_max_us: u64,
    /// The request pool, installed once the session owns one. `None` in a state
    /// constructed outside the message loop (tests that drive the host
    /// directly); a session without a pool schedules no background work.
    pool: Option<Arc<TaskPool>>,
}

/// The session's background preparation of the `workspace/symbol` catalog
///
/// The catalog itself is installed in the snapshot's shared cell, which requests
/// read; this state only tracks the speculative work. One generation at a time,
/// a publication requests the current generation, and the state owner starts at
/// most one background build per [`SYMBOL_CATALOG_PREWARM_INTERVAL`], so a burst
/// of edits cannot spend the background class on projecting the same table
/// again and again.
#[derive(Default)]
struct SymbolCatalogPrewarm {
    /// A publication asked for the current generation and no build consumed the
    /// request yet.
    wanted: bool,
    /// The revision of the spawned, unsettled build.
    in_flight: Option<u64>,
    /// The generation a build last ended for, set by its ticket however it ends
    /// (installed, evicted from the queue, or panicked), so a lost job is
    /// retried later instead of keeping the slot forever.
    settled: Arc<AtomicU64>,
    /// Builds this session started and observed settling.
    started: u64,
    completed: u64,
    /// When the last start happened, for the throttle.
    last_started: Option<std::time::Instant>,
    /// The revision [`attempts`](Self::attempts) belongs to.
    attempts_revision: Option<u64>,
    /// Spawn attempts for `attempts_revision`. A lost job is retried, but a
    /// persistent fault (a panic in the background build) cannot spin the
    /// background class forever.
    attempts: u8,
}

/// How many times one generation's preparation may be started.
///
/// One retry covers a job lost to queue eviction; a second loss is treated as a
/// persistent fault (the request then refuses explicitly and the next
/// publication retries).
const SYMBOL_CATALOG_PREWARM_ATTEMPTS: u8 = 2;

/// The minimum interval between two background catalog preparations.
///
/// The catalog is derived from the project generation, so a typing session can
/// move it once per keystroke. Preparing every move would spend a worker on the
/// same projection again and again — a prepared edit costs one incremental
/// projection plus the assembly copy (measured on the reference project:
/// ~0.68 s) — so the start is throttled to one per two seconds. A request that
/// arrives before the next preparation either joins a build already in flight
/// or projects the moved delta itself.
const SYMBOL_CATALOG_PREWARM_INTERVAL: Duration = Duration::from_secs(2);

/// The project boundary whose view may hide nested projects, when the SDK tree
/// lives inside it. An external SDK has no such boundary and shares by root.
fn sdk_isolation(scope: &ProjectScope, sdk_root: &Path) -> Option<PathBuf> {
    scope.is_attached().then(|| scope.root()).and_then(|root| {
        crate::base_db::path_key(sdk_root)
            .starts_with(crate::base_db::path_key(root))
            .then(|| crate::base_db::path_key(root))
    })
}

/// The shared services and memory partitions one project slot binds at start.
/// Grouped so the slot constructor states the inputs once instead of taking
/// each value as a separate argument.
struct ProjectServices {
    inputs: Arc<crate::analysis::shared_inputs::SharedInputs>,
    sdk: Arc<crate::analysis::shared_models::SharedSdkModels>,
    raw_loader_io: Arc<dyn LoaderIo>,
    private_input_budget: Arc<private_inputs::Budget>,
    semantic_cache: Arc<crate::analysis::semantic_cache::SemanticCache>,
    inference_memo: Arc<crate::analysis::inference_memo::InferenceMemo>,
    parse_cache_bytes: usize,
    member_candidate_bytes: usize,
    module_loads_bytes: usize,
}

/// State that follows one project through routing and replacement.
struct ProjectState {
    config: ServerConfig,
    scope: ProjectScope,
    physical_root: PathBuf,
    physical_sdk_root: PathBuf,
    path_aliases: std::cell::RefCell<project_io::PhysicalInputs>,
    /// The URIs whose text the client and the server disagree about (see the
    /// notification policy above): the server's overlay is not the client's
    /// buffer — an edit it could not apply, or a text past the per-file input
    /// limit it refused to hold. Empty in every session where neither
    /// happened, and empty again for a URI as soon as the client sends a whole
    /// document the server can hold.
    desynchronised: std::collections::HashSet<String>,
    host: AnalysisHost,
    current_revision: Arc<AtomicU64>,
    /// The bounded watched-file policy (see `super::watcher`): a notification
    /// is enqueued here and the policy's flush rules decide when it becomes an
    /// observation.
    watcher: WatchBatcher,
    /// The check targets the last project load enumerated
    /// ([`ProjectLoad::targets`]), retained so `workspace/diagnostic` can plan
    /// over the project **without walking the disk on the query path** (issue
    /// The plan intersects this list with the snapshot's published
    /// inputs; a load that enumerates nothing leaves it empty and the workspace
    /// report says so rather than claiming a clean project.
    ///
    /// `None` means **no project build has published an enumeration for the
    /// project the session serves now** — the session has not loaded one yet, or
    /// the project was replaced ([`reload_project`](ServerState::reload_project)). It is
    /// deliberately distinct from `Some(vec![])`, which is a project build's own
    /// statement that the project has no check targets: only a project
    /// publication writes this field, and an **empty** enumeration replaces the
    /// previous generation's list instead of being ignored, so a pull can never
    /// plan over targets the project no longer has.
    project_targets: Option<Vec<PathBuf>>,
    /// The host revision whose one bounded workspace preparation already ran.
    /// Mirrors the rename gate's once-per-revision attempt: a project whose
    /// table is complete never pays, and one that is not pays at most once per
    /// revision however many pulls arrive.
    workspace_prepare_revision: Option<u64>,
    /// The last workspace completeness this project announced.
    ///
    /// Shared with the request pool because the report is computed off the
    /// state-owner thread; the lock covers only the announcement decision, and
    /// a fresh session starts with nothing announced.
    workspace_publication: Arc<Mutex<WorkspacePublication>>,
    /// The tick the in-flight build is next advanced on, armed for exactly as
    /// long as one is in flight.
    ///
    /// Armed lazily by [`build_deadline`](ServerState::build_deadline) and cleared
    /// once the tick runs, so the interval does not slide forward while
    /// messages arrive: a stream the loop handles without advancing the build
    /// — `workspace/didChangeWatchedFiles` never reaches `handle_message` —
    /// cannot postpone the tick and leave the build suspended forever.
    build_deadline: Option<WatchTick>,
    /// The response slot of an explicit reload, when one is still owed.
    ///
    /// The request id is retained until the build's terminal step, where the
    /// report becomes available. Cancellation clears this slot without
    /// cancelling the build: [`reload_build_in_flight`](Self::reload_build_in_flight)
    /// keeps the terminal side effects separate from the answer.
    pending_reload: Option<RequestId>,
    /// Whether an explicit reload started the build now in flight.
    ///
    /// Separate from [`pending_reload`](Self::pending_reload) on purpose: a
    /// client can cancel the answer while the build it already started must
    /// still reach its terminal watcher recovery and, when the published
    /// revision moved, earn the build-publication refresh. The flag is set by
    /// [`ServerState::reload_project`](ServerState::reload_project), consumed
    /// only by the terminal publication, and cleared when the build is
    /// abandoned.
    reload_build_in_flight: bool,
    /// Whether the "a build is running" trace has been sent for the build that
    /// is in flight now. Reset when a build settles, so the next one
    /// traces again.
    build_trace_sent: std::cell::Cell<bool>,
    /// The watcher batch the **current** step released from the policy and has
    /// not published yet: `None` between steps.
    ///
    /// It is custody, not a status flag. The policy hands a released batch over
    /// (`std::mem::take` out of its pending set), so between that and the host's
    /// publication the client's events exist nowhere else — a local that an
    /// unwind would drop. Holding them in the state owner is what lets the panic
    /// boundary hand them back instead of losing them silently.
    in_flight_watch: Option<Vec<WatchedChange>>,
    /// The project's persistent public-surface index, or
    /// `None` when the switch is off.
    ///
    /// `None` is structural: no store is opened, no generation is loaded or
    /// built, and the runtime-statistics document reports `enabled = 0`. When
    /// it is `Some`, the first project publication warms or rebuilds the
    /// generation and every later publication updates it.
    persistent_index: Option<crate::server::index_observer::IndexObserver>,
    /// The held generation's occurrence posting, shared with the request table
    /// Empty when the switch is off or no generation has
    /// been observed yet.
    posting_slot: PostingSlot,
    /// The session's previous semantic-token answers, keyed by
    /// `(uri, resultId)` and bounded by `super::semantic_tokens`'s hard caps.
    /// Shared with the request table so `full/delta` can diff against the
    /// answer the client still holds; `didChange`/`didClose`/`reload`/`shutdown`
    /// invalidate it at the session's own lifecycle points.
    semantic_tokens: Arc<Mutex<SemanticTokensCache>>,
    /// The background preparation this project has in flight, and the requests
    /// waiting for it. Empty in every session where no prepared
    /// capability ever needed an unpublished input.
    preparation: Preparation,
    sdk_warmup: super::warmup::SdkWarmup,
    private_inputs: Arc<private_inputs::Lease>,
    /// This slot's background preparation of the `workspace/symbol` catalog
    /// One slot per project: two project slots have their own
    /// snapshots, so each generation is prepared where it is read.
    symbol_prewarm: SymbolCatalogPrewarm,
    /// The process-owned raw SDK model cache. Models are immutable and keyed
    /// with the shared input observation generation; project configuration and
    /// filtered surfaces never enter this holder.
    shared_sdk: Arc<crate::analysis::shared_models::SharedSdkModels>,
}

impl ProjectState {
    fn handlers(
        &self,
        hover_markup: lsp_types::MarkupKind,
        trace_policy: TracePolicy,
        workspace_symbol_resolve: bool,
    ) -> Vec<Box<dyn RequestHandler>> {
        handler_table_with_log(
            hover_markup,
            diagnostic_profile(&self.scope),
            Arc::clone(&self.posting_slot),
            Some(trace_policy),
            workspace_symbol_resolve,
            Arc::clone(&self.semantic_tokens),
        )
    }

    fn start(
        config: &ServerConfig,
        scope: &ProjectScope,
        policy: WatchPolicy,
        resolve_environment: bool,
        load_sdk: bool,
        services: &ProjectServices,
    ) -> anyhow::Result<(Self, ServerConfig)> {
        let shared_inputs = services.inputs.clone();
        let shared_sdk = services.sdk.clone();
        let raw_loader_io = &services.raw_loader_io;
        let private_input_budget = &services.private_input_budget;
        let loader_io: Arc<dyn LoaderIo> = shared_inputs.clone();
        let environment_root = match scope {
            ProjectScope::Attached { root, .. } => root,
            // Loose files still use the startup environment for SDK queries.
            ProjectScope::Detached { .. } => &config.project_root,
        };
        let scoped_config = if resolve_environment {
            config
                .for_project(environment_root)
                .map_err(anyhow::Error::msg)?
        } else {
            config.clone()
        };
        let config = &scoped_config;
        if config.verbose() {
            eprintln!(
                "project environment: root={} sdk={} cache={}",
                config.project_root.display(),
                config.sdk_root.display(),
                config.cache_root.display()
            );
        }
        let private_inputs = private_input_budget.project();
        let loader_io = project_io::ProjectIo::wrap(
            loader_io,
            Arc::clone(raw_loader_io),
            scope.root(),
            scope.is_attached(),
            private_inputs.clone(),
        );
        let project = Arc::new(project_for_scope(scope)?);
        // A detached replacement slot created by an unload starts with an
        // empty SDK when it has no document to serve: loading one would pin
        // the process-owned model after its last real project consumer left.
        let sdk = if load_sdk {
            shared_sdk.load(
                loader_io.as_ref(),
                &config.sdk_root,
                sdk_isolation(scope, &config.sdk_root).as_deref(),
            )
        } else {
            Arc::new(crate::resolution::sdk::SdkModel::empty())
        };
        // The configuration schema adapter is driven from the DevEco root the
        // caller supplied through `ServerConfig::with_deveco_root` — `hapx serve
        // lsp --experimental` passes the toolchain root it already discovered,
        // so no search happens here. No root means no schema load at all:
        // `load_registry` is not called and every role stays `NoSchema`.
        // Schemas are load-time-only: a watcher batch deliberately does not
        // re-drive the adapter.
        // a Schema that lives inside an archive needs a read-only,
        // editor-openable representation before any of its fields can be a
        // definition target. That representation is published below the cache
        // root the caller already owns, at load time, and this is the only place
        // the directory is chosen. Nothing is ever written inside
        // `deveco_root`/`sdk_root`: a vendor installation stays exactly as the
        // user installed it, and a mirror failure degrades to no definition for
        // that role rather than to a write outside hapx's own surface.
        let schema_mirror = SchemaMirror::new(config.cache_root.join("schema-definitions"));
        let mut host = AnalysisHost::with_loader_io(project, sdk, loader_io)
            .with_load_budget(config.load_budget())
            .with_step_budget(config.step_budget())
            .with_deveco_root(config.deveco_root().map(|root| root.to_path_buf()))
            .with_schema_mirror(schema_mirror)
            .with_shared_inputs(shared_inputs);
        host = host
            .with_parse_cache_budget(services.parse_cache_bytes)
            .with_semantic_and_inference_caches(
                services.semantic_cache.clone(),
                services.inference_memo.clone(),
            )
            .with_member_candidate_budget(services.member_candidate_bytes)
            .with_module_load_budget(services.module_loads_bytes);
        // The preload is **started**, not drained. The state owner
        // returns to its message loop immediately, and the loop advances the
        // build on its own tick while one is in flight — `handle_message`
        // additionally advances it by `build_steps_per_request` steps before
        // each request — so a client that sends nothing while the project loads
        // still gets a build that reaches its terminal step, and a client that
        // sends a whole-project request mid-load **waits** for a bounded number
        // of steps and is refused if the build is still running.
        //
        // Nothing is published until the build's terminal step, so every answer
        // in between is either refused or served by the generation that existed
        // before the load — never by a half-built table. A detached file
        // service has no project table to build: it serves its open documents
        // file-locally, so it must not preload the workspace root.
        if scope.is_attached() {
            host.begin_project_build();
        }
        Ok((
            Self::new(
                host,
                config,
                scope.clone(),
                policy,
                shared_sdk,
                private_inputs,
            ),
            scoped_config,
        ))
    }

    fn new(
        host: AnalysisHost,
        config: &ServerConfig,
        scope: ProjectScope,
        policy: WatchPolicy,
        shared_sdk: Arc<crate::analysis::shared_models::SharedSdkModels>,
        private_inputs: Arc<private_inputs::Lease>,
    ) -> Self {
        let revision = host.revision();
        let attached = scope.is_attached();
        host.snapshot()
            .member_candidate_cell()
            .use_background_preparation();
        // The posting slot is created before the observer so both the request
        // table and the observer thread share one slot.
        let posting_slot: PostingSlot = Arc::new(Mutex::new(None));
        let persistent_index = (config.persistent_index() && attached).then(|| {
            crate::server::index_observer::IndexObserver::new(
                crate::index::PersistentIndex::new(config.persistent_index_root()),
                Arc::clone(&posting_slot),
            )
        });
        Self {
            config: config.clone(),
            physical_root: crate::project::scope::canonical_identity(scope.root()),
            physical_sdk_root: crate::project::scope::canonical_identity(&config.sdk_root),
            path_aliases: std::cell::RefCell::new(project_io::PhysicalInputs::default()),
            scope,
            desynchronised: std::collections::HashSet::new(),
            host,
            current_revision: Arc::new(AtomicU64::new(revision)),
            watcher: WatchBatcher::new(policy),
            project_targets: None,
            workspace_prepare_revision: None,
            workspace_publication: Arc::new(Mutex::new(WorkspacePublication::default())),
            build_deadline: None,
            pending_reload: None,
            reload_build_in_flight: false,
            build_trace_sent: std::cell::Cell::new(false),
            in_flight_watch: None,
            // A detached file service has no project declaration surface, and
            // two slots sharing one cache root would otherwise race to publish
            // the same generation.
            persistent_index,
            posting_slot,
            semantic_tokens: Arc::new(Mutex::new(SemanticTokensCache::default())),
            preparation: Preparation::default(),
            sdk_warmup: super::warmup::SdkWarmup::default(),
            private_inputs,
            symbol_prewarm: SymbolCatalogPrewarm::default(),
            shared_sdk,
        }
    }
}

impl ProjectState {
    /// Ask for the current generation's `workspace/symbol` catalog to be
    /// prepared in the background.
    ///
    /// Called on every effective publication: the catalog is derived state of
    /// the project generation, so keeping it current is publication work rather
    /// than request work. It only sets a flag; the start happens in
    /// [`start_symbol_catalog_prewarm`](Self::start_symbol_catalog_prewarm),
    /// throttled and coalesced, so a publication never waits for a build.
    fn request_symbol_catalog_prewarm(&mut self) {
        if self.scope.is_attached() {
            self.symbol_prewarm.wanted = true;
        }
    }

    /// Start the requested catalog preparation when it can run.
    ///
    /// Conditions: the session owns a request pool, a publication asked for the
    /// generation, no build owns the host (a building generation is not a whole
    /// table yet), the publication can serve whole-project answers at all, and
    /// the throttle since the previous start has elapsed. The job is exactly one
    /// catalog build on a background worker: the state owner only queues it.
    fn start_symbol_catalog_prewarm(&mut self, pool: &TaskPool) {
        // Retire a settled job first: a build that ended (installed, evicted or
        // panicked) must not keep the slot forever.
        if let Some(revision) = self.symbol_prewarm.in_flight
            && self.symbol_prewarm.settled.load(Ordering::Acquire) >= revision
        {
            self.symbol_prewarm.in_flight = None;
            self.symbol_prewarm.completed = self.symbol_prewarm.completed.saturating_add(1);
            // The job ended without installing (queue eviction or a panic): ask
            // for the generation again so a lost speculative job does not leave
            // the session unprepared until the next publication.
            if self.host.snapshot().symbol_catalog_if_ready().is_none()
                && self.symbol_prewarm.attempts < SYMBOL_CATALOG_PREWARM_ATTEMPTS
            {
                self.symbol_prewarm.wanted = true;
            }
        }
        if !self.symbol_prewarm.wanted || self.symbol_prewarm.in_flight.is_some() {
            return;
        }
        if self.host.build_in_flight() {
            return;
        }
        if let Some(last) = self.symbol_prewarm.last_started
            && last.elapsed() < SYMBOL_CATALOG_PREWARM_INTERVAL
        {
            return;
        }
        let snapshot = self.host.snapshot();
        // A generation that cannot serve a whole-project answer has nothing to
        // prepare; the request gate refuses it independently.
        if !snapshot.whole_project_answers_allowed() {
            return;
        }
        let revision = snapshot.revision;
        if self.symbol_prewarm.attempts_revision != Some(revision) {
            self.symbol_prewarm.attempts_revision = Some(revision);
            self.symbol_prewarm.attempts = 0;
        }
        if self.symbol_prewarm.attempts >= SYMBOL_CATALOG_PREWARM_ATTEMPTS {
            self.symbol_prewarm.wanted = false;
            return;
        }
        let Some(ticket) =
            snapshot.begin_symbol_catalog_prewarm(Arc::clone(&self.symbol_prewarm.settled))
        else {
            // Already prepared, or a foreground caller is building it: there is
            // nothing to start and nothing to retry.
            self.symbol_prewarm.wanted = false;
            return;
        };
        self.symbol_prewarm.wanted = false;
        self.symbol_prewarm.attempts = self.symbol_prewarm.attempts.saturating_add(1);
        self.symbol_prewarm.in_flight = Some(revision);
        self.symbol_prewarm.started = self.symbol_prewarm.started.saturating_add(1);
        self.symbol_prewarm.last_started = Some(std::time::Instant::now());
        // A lost job (queue eviction or a panic) drops the ticket, which ends the
        // flight and records the settlement, so a later tick retries instead of
        // waiting forever.
        let _ = pool.spawn(
            JobClass::Background,
            move || {
                let _report = ticket.build(snapshot);
            },
            || {},
        );
    }

    /// Whether the loop's tick can spend a step on catalog preparation.
    fn symbol_catalog_prewarm_pending(&self) -> bool {
        self.symbol_prewarm.wanted || self.symbol_prewarm.in_flight.is_some()
    }

    /// This slot's background catalog preparation as a JSON observation
    /// (test-only, see [`TEST_SYMBOL_PREWARM_METHOD`]).
    #[cfg(test)]
    fn symbol_catalog_prewarm_report(&self) -> serde_json::Value {
        let snapshot = self.host.snapshot();
        let counters = snapshot.symbol_catalog_counters();
        let ready = snapshot.symbol_catalog_if_ready().map(|catalog| {
            serde_json::json!({
                "revision": catalog.revision,
                "files": catalog.files.len(),
                "entries": catalog.entries.len(),
                "complete": catalog.complete(),
            })
        });
        serde_json::json!({
            "wanted": self.symbol_prewarm.wanted,
            "inFlight": self.symbol_prewarm.in_flight,
            "started": self.symbol_prewarm.started,
            "completed": self.symbol_prewarm.completed,
            "revision": snapshot.revision,
            "catalogBuilds": snapshot.symbol_catalog_builds(),
            "catalogCounters": {
                "builds": counters.builds,
                "cacheHits": counters.cache_hits,
                "filesScanned": counters.files_scanned,
                "residentBytes": counters.resident_bytes,
            },
            "ready": ready,
        })
    }
}

impl ServerState {
    /// Build the state owner and preload the project (roadmap R1).
    ///
    /// One project load publishes every check target below the discovered
    /// source roots and its import closure as inputs *before* the first
    /// request is served, so later queries answer from the database instead of
    /// reading the filesystem one path at a time. The load is bounded by
    /// [`ServerConfig::load_budget`]; a budget it cannot satisfy truncates the
    /// load and is reported through `AnalysisHost::input_completeness`, never
    /// as a failed handshake.
    ///
    /// What the preload could not read is told to the client as well
    /// ([`trace_load_gaps`]): this is the one route whose load report is
    /// dropped by design (nothing answers with it), so a silent gap here is a
    /// server that looks healthy while answering from a prefix of the project.
    ///
    /// The watcher registration is built from the `initialize` capabilities by
    /// the caller ([`WatcherRegistration::for_client`]) and handed in, because
    /// the gate is a client fact the state owner does not otherwise model.
    fn new(
        config: &ServerConfig,
        discovery: ScopeReport,
        loader_io: Arc<dyn LoaderIo>,
        connection: &Connection,
        policy: WatchPolicy,
        watcher_registration: WatcherRegistration,
        capabilities: &lsp_types::ClientCapabilities,
    ) -> anyhow::Result<ServerState> {
        let raw_loader_io = loader_io;
        let memory = config.memory_budget();
        let shared_inputs = Arc::new(crate::analysis::shared_inputs::SharedInputs::observed(
            raw_loader_io.clone(),
            memory.shared_inputs_bytes(),
        ));
        let loader_io: Arc<dyn LoaderIo> = shared_inputs.clone();
        let shared_sdk = Arc::new(crate::analysis::shared_models::SharedSdkModels::new(
            shared_inputs.clone(),
        ));
        let private_input_budget = private_inputs::Budget::new(memory.private_inputs_bytes());
        let semantic_cache = Arc::new(crate::analysis::semantic_cache::SemanticCache::new(
            memory.semantic_cache_bytes(),
        ));
        let inference_memo = Arc::new(crate::analysis::inference_memo::InferenceMemo::new(
            memory.inference_memo_bytes(),
        ));
        let services = ProjectServices {
            inputs: shared_inputs.clone(),
            sdk: shared_sdk.clone(),
            raw_loader_io: raw_loader_io.clone(),
            private_input_budget: private_input_budget.clone(),
            semantic_cache: semantic_cache.clone(),
            inference_memo: inference_memo.clone(),
            parse_cache_bytes: memory.parse_cache_bytes(),
            member_candidate_bytes: memory.member_candidates_bytes(),
            module_loads_bytes: memory.module_loads_bytes(),
        };
        let mut discovery = discovery;
        let mut started = None;
        let mut failure = None;
        let candidates = if discovery.projects.is_empty() {
            vec![discovery.scope.clone()]
        } else {
            discovery
                .projects
                .iter()
                .map(|project| ProjectScope::Attached {
                    root: project.root.clone(),
                    source: project.source,
                })
                .collect()
        };
        for scope in candidates {
            match ProjectState::start(config, &scope, policy, true, true, &services) {
                Ok((project, _)) => {
                    started = Some(project);
                    break;
                }
                Err(error) => {
                    let message = format!(
                        "project {} failed to initialize: {error}",
                        scope.root().display()
                    );
                    trace(
                        &TracePolicy::new(connection.sender.raw().clone()),
                        message.clone(),
                    );
                    failure = Some(message);
                }
            }
        }
        let project = started.ok_or_else(|| {
            anyhow::anyhow!(failure.unwrap_or_else(|| "no usable workspace context".to_owned()))
        })?;
        discovery.scope = project.scope.clone();
        let state = ServerState {
            config: config.clone(),
            trace: TracePolicy::new(connection.sender.raw().clone()),
            discovery,
            loader_io,
            shared_inputs,
            shared_sdk,
            project,
            parked_projects: Vec::new(),
            paused_projects: std::collections::BTreeMap::new(),
            discovery_policy: config.discovery(),
            watch_policy: policy,
            initializing_workspace: true,
            raw_loader_io,
            private_input_budget,
            semantic_cache,
            inference_memo,
            clock: MonotonicClock::new(),
            watcher_registration,
            build_steps_per_request: config.build_steps_per_message(),
            // The watcher policy's tick domain is milliseconds, so the
            // configured interval is read in that unit. A sub-millisecond
            // interval is still a wait of at least one tick rather than a
            // zero-length receive.
            build_tick: u64::try_from(config.build_tick().as_millis())
                .unwrap_or(u64::MAX)
                .max(1),
            diagnostic_refresh: DiagnosticRefresh::for_client(capabilities),
            // the sampler is built **only** when the session asked
            // for a level. This is the whole `off` contract at the session
            // level — there is no worker to park, no queue to drain and no sink
            // to open, because none was constructed.
            //
            // which sink it is built over is the session's
            // configured log channel. The protocol channel is the connection's
            // own outgoing sender, so the summary reaches a real client; the
            // JSONL channel is stderr, and neither is stdout.
            metrics_sampler: {
                let memory = config.memory_stats();
                (memory.level() != crate::metrics::Level::Off).then(|| {
                    let sink: Box<dyn crate::metrics::sampler::Sink> = match memory.log() {
                        crate::MemoryLog::Protocol => {
                            Box::new(crate::metrics::sampler::LogMessageSink::new(
                                connection.sender.raw().clone(),
                            ))
                        }
                        crate::MemoryLog::Jsonl => Box::new(crate::metrics::sampler::JsonlSink),
                    };
                    crate::metrics::sampler::Sampler::start(sink)
                })
            },
            metrics_deadline: None,
            metrics_tick: u64::try_from(config.memory_stats().interval().as_millis())
                .unwrap_or(u64::MAX)
                .max(1),
            #[cfg(debug_assertions)]
            stage_tap: None,
            outcomes: super::outcomes::OutcomeMeter::new(),
            state_owner_stalls: 0,
            state_owner_stall_max_us: 0,
            pool: None,
        };
        Ok(state)
    }

    /// Tell the client a build is running, **once**, at the first suspension.
    ///
    /// A load that finishes inside one step suspends zero times and says
    /// nothing: there is no window in which an answer could be refused, so a
    /// trace would be pure noise on every healthy startup. A load that *does*
    /// suspend is one whose answers can be refused, and a client that was never
    /// told would read that refusal as a broken server.
    fn trace_project_build_suspended(&self) {
        if self.project.build_trace_sent.replace(true) {
            return;
        }
        trace(
            &self.trace,
            "the project file table is being built in the background; whole-project answers \
             (completion, auto-import) wait for it and are refused rather than shortened while \
             it runs"
                .to_string(),
        );
    }

    /// Re-discover the project and its SDK, then **start** a stepped reload.
    ///
    /// The discovery is synchronous — a handful of manifest reads, not a project
    /// walk — but the load it triggers is stepped by the state owner, so the
    /// reload does not block the message loop for as long as a large project
    /// takes to read. The client's response is sent from the build's terminal
    /// step ([`finish_reload_build`](Self::finish_reload_build)), which is
    /// also where the watcher recovery completes.
    ///
    /// The publication is one atomic input transaction inside the host: a
    /// snapshot captured earlier keeps the old project, the old inputs and its
    /// own completeness value. The reload's answer carries the load's *counts*
    /// ([`ReloadReport::failures`]/`truncated`); the paths and reasons are told
    /// through [`trace_load_gaps`], so a client learns what the numbers mean.
    ///
    /// # The reload is the watcher policy's recovery rule
    ///
    /// A fresh enumeration supersedes the events the policy held, so the degraded
    /// fact is withdrawn and the reset runs. That must happen **after** the load
    /// it belongs to exists, or a failed reload would clear the degraded mark on
    /// the strength of a load that never published. Events queued before the
    /// reload are applied first (a non-degraded policy), so a discovery that then
    /// fails has still kept the client's observations; a **degraded** policy does
    /// not apply its held set.
    ///
    /// [`ReloadReport`]: crate::server::dispatch::ReloadReport
    fn reload_project(&mut self, connection: &Connection) -> anyhow::Result<()> {
        // Reload stays inside the selected slot; manifest-driven ownership
        // changes are planned by the workspace manager before dispatch.
        let project = Arc::new(project_for_scope(&self.project.scope)?);
        let sdk = self.project.shared_sdk.load(
            self.loader_io.as_ref(),
            &self.project.config.sdk_root,
            sdk_isolation(&self.project.scope, &self.project.config.sdk_root).as_deref(),
        );
        if !self.project.watcher.is_degraded() {
            self.flush_watcher(connection, WatchFlushTrigger::Reload);
        }
        self.project
            .host
            .begin_project_reload(project, sdk)
            .map_err(anyhow::Error::from)?;
        // every cached token answer was classified over the
        // project/SDK generation that was just replaced.
        if let Ok(mut cache) = self.project.semantic_tokens.lock() {
            cache.invalidate_all();
        }
        // The replaced project's enumeration describes a project this session
        // no longer serves: until the new build publishes its own, the pull must
        // have no list to plan over rather than the previous generation's
        self.project.project_targets = None;
        // A second reload before the first finished replaces it: the older
        // client request is answered as superseded rather than left waiting, and
        // the newest one owns the build.
        self.abandon_pending_reload(connection);
        // This build is an explicit reload even if its answer is cancelled
        // before the terminal step: the terminal still owns the watcher
        // recovery and the build-publication refresh.
        self.project.reload_build_in_flight = true;
        // The rediscovery moved the host revision (a replaced project or SDK is
        // snapshot-visible state), and the client-visible revision must move
        // with it **now**, not at the build's terminal step. A pooled request
        // that arrives during the build otherwise compares its snapshot's new
        // revision against the still-old published one and is refused with
        // `ContentModified`, which is both false (the document did not change)
        // and fatal for capabilities that cannot be retried (`textDocument/
        // diagnostic`, `completionItem/resolve`). The build publishes its own
        // inputs under a further revision, so a snapshot taken in this window
        // still never shares a revision with one taken after it.
        self.publish_input_commit(connection, RefreshSource::ReloadRediscovery);
        Ok(())
    }

    fn publish_revision(&mut self) {
        let paths = self.project.host.publication_input_paths();
        self.project
            .path_aliases
            .borrow_mut()
            .record(self.loader_io.as_ref(), paths.aliases);
        self.project.private_inputs.retain(&paths.retained);
        self.project
            .current_revision
            .store(self.project.host.revision(), Ordering::Release);
        // The publication moved the generation: keep the derived catalog close
        // to it without making this path wait for the build.
        self.project.request_symbol_catalog_prewarm();
        if let Some(pool) = self.pool.clone() {
            self.project.start_symbol_catalog_prewarm(&pool);
        }
    }

    /// Publish a **completed atomic input commit**: the client-visible revision
    /// moves, and the coalesced `workspace/diagnostic/refresh` scheduler is
    /// told.
    ///
    /// One funnel, so "the refresh is asked only after the new snapshot is
    /// visible" is structural: [`note_input_commit`](DiagnosticRefresh::note_input_commit)
    /// runs strictly after [`publish_revision`](Self::publish_revision), and
    /// every route that commits diagnostic inputs (document edits, watcher
    /// batches, the degradation transition, reload rediscovery and the build's
    /// terminal publication) goes through here. Routes that *refuse* or *drop*
    /// an input publish nothing and therefore ask for nothing.
    ///
    /// `source` names the route for the session's refresh-reason observation
    /// and whether the publication moved the host revision is
    /// measured here — not assumed — so a route that reached the funnel without
    /// an effective change is counted as one instead of staying invisible. A
    /// publication that moved no revision asks for nothing: the
    /// client-visible snapshot is the one the client already holds, so a
    /// refresh would tell it to re-pull a report that cannot have changed. The
    /// reload of an unchanged project is exactly that case — its rediscovery
    /// moves the revision and asks once, and its build's terminal publication
    /// finds nothing further and asks nothing.
    ///
    /// `prepare_workspace_diagnostics` and the request-scoped prepared-answer
    /// load in `PooledPrepared` deliberately keep the bare
    /// [`publish_revision`](Self::publish_revision): load preparation is
    /// not an input commit, and asking the client to re-pull right after it
    /// pulled is the refresh/pull loop this distinction exists to prevent.
    fn publish_input_commit(&mut self, connection: &Connection, source: RefreshSource) {
        let previous = self.project.current_revision.load(Ordering::Acquire);
        let revision = self.project.host.revision();
        self.publish_revision();
        let effective = revision != previous;
        if let Some(request) =
            self.diagnostic_refresh
                .note_input_commit(source, effective, self.now())
        {
            let _ = connection.sender.send(Message::Request(request));
        }
    }

    /// Apply one `$/setTrace` notification.
    ///
    /// The parse lives in [`TraceLevel::from_params`], the same one the broker
    /// uses before forwarding, so both servers accept exactly the standard
    /// values. An invalid value is safe: the current level stays in force and
    /// the client gets one bounded warning.
    fn apply_trace_level(&self, params: &serde_json::Value) {
        match TraceLevel::from_params(params) {
            Ok(level) => self.trace.set(level),
            Err(error) => self.trace.report_invalid(&error),
        }
    }

    /// Count one client diagnostic pull at the session boundary, so the
    /// refresh-reason observation can relate the refreshes the server asked for
    /// to the pulls the client actually sent. It decides nothing.
    ///
    /// Counted where the loop receives the request — [`release_deferred`]'s
    /// re-dispatch of a parked pull calls `handle_message` directly, so a pull
    /// that waited for a build is still counted exactly once.
    ///
    /// [`release_deferred`]: Self::release_deferred
    fn note_diagnostic_pull(&mut self, method: &str) {
        match method {
            "textDocument/diagnostic" => self
                .diagnostic_refresh
                .note_diagnostic_pull(DiagnosticsPull::Document),
            "workspace/diagnostic" => self
                .diagnostic_refresh
                .note_diagnostic_pull(DiagnosticsPull::Workspace),
            _ => {}
        }
    }

    /// The tick the in-flight refresh request's response budget expires, if
    /// one is armed.
    fn refresh_deadline(&self) -> Option<WatchTick> {
        self.diagnostic_refresh.deadline()
    }

    /// Whether the in-flight refresh request has outlived its budget.
    fn refresh_due(&self) -> bool {
        self.diagnostic_refresh.is_due(self.now())
    }

    /// Apply what a refresh observation says: record a failure with one trace,
    /// and send the single coalesced follow-up a due commit owes, if any.
    fn dispatch_refresh_settled(&self, connection: &Connection, settled: RefreshSettled) {
        let (record, follow_up) = match settled {
            RefreshSettled::Ignored => return,
            RefreshSettled::Settled { follow_up } => (None, follow_up),
            RefreshSettled::Failed { record, follow_up } => (Some(record), follow_up),
        };
        if let Some(record) = record {
            trace(&self.trace, record);
        }
        if let Some(request) = follow_up {
            let _ = connection.sender.send(Message::Request(request));
        }
    }

    /// The loop's timeout step for an unanswered refresh request: release the
    /// slot, record the silence, and let the follow-up (if any) and every later
    /// commit through again.
    fn take_refresh_timeout(&mut self, connection: &Connection) {
        let now = self.now();
        let settled = self.diagnostic_refresh.take_timeout(now);
        self.dispatch_refresh_settled(connection, settled);
    }

    /// Advance an in-flight project build by at most
    /// [`build_steps_per_request`](Self::build_steps_per_request) steps, and
    /// report whether it is still running.
    ///
    /// This is how a whole-project request **waits** for a build instead of
    /// being refused while one is running, and how any other message (a
    /// notification) drives it. Every step is bounded
    /// ([`AnalysisHost::step_project_build`]), so the wait is bounded too: the
    /// state owner returns to its message loop after this many steps whatever
    /// the project's size.
    ///
    /// The loop's own [`advance_project_build_tick`](Self::advance_project_build_tick)
    /// is the same path with a one-step bound.
    fn advance_project_build(&mut self, connection: &Connection) -> bool {
        self.advance_project_build_bounded(connection, self.build_steps_per_request)
    }

    /// Advance an in-flight project build by exactly **one** bounded step: the
    /// autonomous tick the message loop owns while a build is in flight (issue
    ///
    /// One batch and not a message's multi-step bound on purpose. A tick is
    /// the loop's progress while the client is silent, so it must leave the
    /// state owner free to answer whatever arrives next; a tick that ran the
    /// per-message bound could hold the loop for a multiple of one batch with
    /// no message to justify it.
    ///
    /// The tick that just ran is spent either way: the next
    /// [`build_deadline`](Self::build_deadline) arms a fresh one, so the build
    /// advances one batch per interval instead of running back to back.
    fn advance_project_build_tick(&mut self, connection: &Connection) -> bool {
        let running = self.advance_project_build_bounded(connection, 1);
        self.project.build_deadline = None;
        running
    }

    /// The one shared build-advance path: run at most `steps` bounded
    /// [`AnalysisHost::step_project_build`] calls and publish the terminal one.
    ///
    /// Nothing is published by a suspended step, so the revision only moves
    /// when the build reaches its terminal step — and then the client-visible
    /// revision is republished, exactly as [`prepare_workspace_diagnostics`]
    /// does after its own load.
    ///
    /// The build's terminal step is also where the check-target enumeration
    /// becomes available, so `project_targets` is refreshed from the finished
    /// load: a `workspace/diagnostic` pull that arrives after the build must
    /// plan over the targets the build enumerated, not the empty list a
    /// not-yet-preloaded state carries.
    ///
    /// [`prepare_workspace_diagnostics`]: Self::prepare_workspace_diagnostics
    fn advance_project_build_bounded(&mut self, connection: &Connection, steps: usize) -> bool {
        if !self.project.host.build_in_flight() {
            return false;
        }
        let mut finished = None;
        for _ in 0..steps {
            match self.project.host.step_project_build() {
                ProjectBuildStep::Suspended => {
                    self.trace_project_build_suspended();
                    continue;
                }
                ProjectBuildStep::Finished(load) => {
                    finished = Some(load);
                    break;
                }
                ProjectBuildStep::Refused(error) => {
                    trace(
                        &self.trace,
                        format!(
                            "the project build was not published; the previous generation remains \
                             active because {error}"
                        ),
                    );
                    self.abandon_pending_reload_because(
                        connection,
                        &format!(
                            "the project generation was not published; the previous generation \
                             remains active: {error}"
                        ),
                    );
                    break;
                }
            }
        }
        if let Some(load) = finished {
            self.publish_finished_build(connection, &load);
        }
        self.project.host.build_in_flight()
    }

    /// Time one state-owner step and report a stall.
    ///
    /// The threshold is a failure detector for the interactive thread running a
    /// long computation, not an SLO: a step under it is not
    /// "good", and a step over it is the shape the issue forbids. The trace is
    /// bounded and naming the class/kind is enough to find the path; no source
    /// text, path or client payload enters it.
    fn record_state_owner_step(&mut self, class: MessageClass, kind: StepKind, elapsed: Duration) {
        if elapsed < STATE_OWNER_STALL_THRESHOLD {
            return;
        }
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.state_owner_stalls = self.state_owner_stalls.saturating_add(1);
        self.state_owner_stall_max_us = self.state_owner_stall_max_us.max(micros);
        trace(
            &self.trace,
            format!(
                "state-owner stall #{} for {} ({kind:?}) took {micros} us, past the {} ms \
                 threshold (max {} us)",
                self.state_owner_stalls,
                class.subject(),
                STATE_OWNER_STALL_THRESHOLD.as_millis(),
                self.state_owner_stall_max_us
            ),
        );
    }

    /// The stall detector's counters (test seam): `(stalls, max_us)`.
    #[cfg(test)]
    fn state_owner_stall_counters(&self) -> (u64, u64) {
        (self.state_owner_stalls, self.state_owner_stall_max_us)
    }

    /// Wait for the observer to finish an observation at or after `revision`.
    ///
    /// Test seam: the observation is asynchronous by contract, so a test that
    /// reads the posting or the copied stats needs one explicit barrier
    /// instead of a sleep.
    #[cfg(test)]
    fn wait_for_persistent_index(&self, revision: u64) -> bool {
        self.project
            .persistent_index
            .as_ref()
            .is_some_and(|observer| {
                observer.wait_observed(revision, std::time::Duration::from_secs(60))
            })
    }

    /// Hand the just-published generation to the persistent-index observer,
    /// when the session enabled one.
    ///
    /// One call per publication. Nothing here can change an answer the session
    /// gives; the index is a measurement input for `arkts/runtimeStats` until a
    /// later slice consumes it. Since the state owner only hands
    /// over the immutable snapshot: the load/rebuild/hash/encode half runs on
    /// [`IndexObserver`](super::index_observer::IndexObserver)'s thread.
    fn refresh_persistent_index(&mut self) {
        let Some(index) = self.project.persistent_index.as_ref() else {
            return;
        };
        // Hand the immutable snapshot over and return: the observer loads,
        // rebuilds, hashes and encodes on its own thread, and publishes the
        // generation's posting only after it finished. The state
        // owner never re-hashes or re-encodes the index here.
        let snapshot = self.project.host.snapshot();
        #[cfg(debug_assertions)]
        index.request(&snapshot, self.stage_tap.clone());
        #[cfg(not(debug_assertions))]
        index.request(&snapshot);
    }

    /// Publish a build's **terminal** step: the whole new generation at once,
    /// and the reload response that was owed for it.
    ///
    /// Both advance paths end here, so the terminal work — trace the load's
    /// gaps, refresh `project_targets`, record the preparation revision,
    /// republish the client-visible revision, answer a waiting explicit reload
    /// through [`finish_reload_build`] — has exactly one implementation and
    /// cannot disagree between a tick and a message.
    ///
    /// [`finish_reload_build`]: Self::finish_reload_build
    fn publish_finished_build(&mut self, connection: &Connection, load: &ProjectLoad) {
        // The first project publication is cold; every later one supersedes a
        // generation this session already served.
        #[cfg(debug_assertions)]
        let publication_temperature = if self.project.workspace_prepare_revision.is_none() {
            "cold"
        } else {
            "hot"
        };
        #[cfg(debug_assertions)]
        self.record_publication_stage("publish_start", publication_temperature);
        self.project.build_trace_sent.set(false);
        // requests that deferred to this shared build are released
        // by the loop's next iteration, once the generation below is published.
        self.project.preparation.release = true;
        trace_load_gaps(
            &self.trace,
            "the project build",
            self.discovery.scope.root(),
            &load.report,
        );
        self.project.project_targets = Some(load.targets.clone());
        self.project.workspace_prepare_revision = Some(self.project.host.revision());
        // the terminal publication of a build started by an
        // explicit reload is an input commit and asks for a refresh; the
        // session's **first** publication — the initialize preload — is not. A
        // client cannot hold a stale report of a snapshot it has never pulled,
        // and the acceptance trigger is the reload, not the startup. The fact
        // is the build's, not the response slot's: a cancelled answer must not
        // turn a reload publication into a silent revision move.
        let explicit_reload = std::mem::take(&mut self.project.reload_build_in_flight);
        if explicit_reload {
            self.publish_input_commit(connection, RefreshSource::BuildPublication);
        } else {
            self.publish_revision();
        }
        // The autonomous import-surface publication can add hundreds of
        // module paths immediately after startup. Index that publication
        // once, instead of building a cold index for each startup snapshot.
        let startup_surface_pending = self.project.persistent_index.is_some()
            && !explicit_reload
            && !self.project.host.import_surface_attempted()
            && self.project.host.has_import_surface_to_load()
            && self
                .project
                .sdk_warmup
                .pending(&self.project.host.snapshot());
        if !startup_surface_pending {
            self.refresh_persistent_index();
        }
        // The terminal step completes the watcher recovery even when the
        // client cancelled the response, and sends the report only while one
        // is still owed.
        self.finish_reload_build(connection, load, explicit_reload);
        #[cfg(debug_assertions)]
        self.record_publication_stage("publish_end", publication_temperature);
    }

    /// Record one publication-phase boundary in the stage trace.
    ///
    /// A terminal publication applies a finished build's transaction and
    /// publishes one generation; nothing in it is keyed to one client request,
    /// so the pair `publish_start`→`publish_end` carries no request id and the
    /// session's current revision. `temperature` is the publication's own
    /// fact — the first publication of a project is cold, a later one is hot —
    /// rather than a fixed label.
    #[cfg(debug_assertions)]
    fn record_publication_stage(&self, stage: &str, temperature: &str) {
        let Some(tap) = &self.stage_tap else {
            return;
        };
        tap.record(crate::trace::record::stage_with_context(
            stage,
            &serde_json::Value::Null,
            &crate::trace::record::StageContext {
                method: "projectPublication",
                revision: self.project.host.revision(),
                queue_depth: 0,
                class: Some("background"),
                temperature: Some(temperature),
                gate: None,
            },
        ));
    }

    /// Complete an explicit reload's terminal work: watcher recovery, and the
    /// report when a response is still owed.
    ///
    /// A reload that the state owner steps cannot answer from inside
    /// [`reload_project`](Self::reload_project): the load has not run yet. The
    /// response is therefore sent from the terminal step, beside the watcher
    /// recovery, so the report the client receives describes exactly the load
    /// that completed — and a client that never gets a terminal step (the
    /// session ended, the build was abandoned) is answered by
    /// [`abandon_pending_reload`](Self::abandon_pending_reload) instead, rather
    /// than left waiting.
    ///
    /// `explicit_reload` is the build's own fact and is independent of
    /// `pending_reload`: `$/cancelRequest` releases the response slot but not
    /// the recovery or the build-publication refresh the terminal step owns.
    ///
    /// [`abandon_pending_reload`]: Self::abandon_pending_reload
    fn finish_reload_build(
        &mut self,
        connection: &Connection,
        load: &ProjectLoad,
        explicit_reload: bool,
    ) {
        if !explicit_reload {
            return;
        }
        // The reload succeeded — the build reached a terminal step and
        // published — so the fresh enumeration supersedes the policy's pending
        // set and the degraded fact is withdrawn. A **failed** load is the one
        // case that does not recover: it published a table the budget or a bad
        // manifest cut, so the held events are still unapplied and the degraded
        // mark stays.
        let recovered = !load.report.truncated && load.report.failures.is_empty();
        if recovered {
            self.project.watcher.reset();
            self.project.host.clear_watcher_degraded();
        }
        let Some(id) = self.project.pending_reload.take() else {
            return;
        };
        let report = ReloadReport::new(
            self.project.host.revision(),
            load,
            self.project.host.input_completeness(),
        );
        let response = match serde_json::to_value(report) {
            Ok(value) => Response::new_ok(id.clone(), value),
            Err(error) => error_response(
                id.clone(),
                ErrorCode::InternalError,
                format!("the reload report could not be serialised: {error}"),
            ),
        };
        let _ = connection.sender.send(Message::Response(response));
    }

    /// Tell the client a reload it is waiting on is still being built.
    ///
    /// A reload whose load does not finish inside one message's step bound is
    /// answered by a **later** step: the loop's own build tick reaches it with
    /// no further traffic, and any message the client sends advances it too.
    /// That is deliberate — the alternative is blocking the message loop for as
    /// long as the project takes — but silence would be indistinguishable from
    /// a hang, so the client is told what is happening and what it should do.
    fn note_reload_pending(&self) {
        trace(
            &self.trace,
            "the project reload is still being built; its report is sent when the build \
             reaches its terminal step, which the server advances on its own build tick and \
             which any further message also advances"
                .to_string(),
        );
    }

    /// Answer a cancelled explicit reload and release its slot.
    ///
    /// The build that was already started keeps running: its publication is a
    /// state-owner transaction and there is nothing to roll back. What the
    /// client can cancel is the answer it is waiting on, exactly as for any
    /// other request; `ProjectState::reload_build_in_flight`
    /// stays set so the terminal step still performs the watcher recovery and
    /// the build-publication refresh.
    fn cancel_pending_reload(&mut self, connection: &Connection, id: &RequestId) {
        if self.project.pending_reload.as_ref() != Some(id) {
            return;
        }
        self.project.pending_reload = None;
        let _ = connection.sender.send(Message::Response(error_response(
            id.clone(),
            ErrorCode::RequestCanceled,
            "request cancelled",
        )));
    }

    /// Answer a waiting explicit reload when its build will never finish
    ///
    /// The load was abandoned — the session is ending, or a synchronous
    /// request-scoped load superseded the cursor — so there is no report to
    /// send. The client is told that plainly instead of being left waiting for
    /// a response that will never come.
    ///
    /// The build fact is cleared even when no response is owed: a cancelled
    /// reload whose build is now abandoned must not mark a later unrelated
    /// build as a reload publication.
    fn abandon_pending_reload(&mut self, connection: &Connection) {
        self.abandon_pending_reload_because(
            connection,
            "the project reload was superseded before it could finish; the server keeps serving \
             the generation it last published — retry the reload",
        );
    }

    /// Answer a reload the project's own unload made impossible,
    /// with the reason that actually happened.
    fn abandon_pending_reload_because(&mut self, connection: &Connection, reason: &str) {
        self.project.reload_build_in_flight = false;
        let Some(id) = self.project.pending_reload.take() else {
            return;
        };
        let _ = connection.sender.send(Message::Response(error_response(
            id,
            ErrorCode::RequestFailed,
            reason.to_string(),
        )));
    }

    /// The **prepare stage** of `workspace/diagnostic`: give the
    /// host one bounded chance to complete its project input table and
    /// re-enumerate the check targets, then return. The answering compute then
    /// runs over the frozen snapshot the load published and reads nothing.
    ///
    /// Two conditions decide it, and both are about honesty rather than cost:
    ///
    /// * a project whose published table **is** its whole check-target set, and
    ///   whose enumeration is already held, needs nothing — a workspace pull
    ///   over a healthy preloaded project performs zero provider reads;
    /// * everything else — the enumeration has never run, a watcher batch
    ///   added or withdrew a target and withdrew the completeness claim, the
    ///   budget truncated the load, a watched-event storm degraded the policy —
    ///   earns exactly one bounded attempt per host revision. The attempt is
    ///   the loader's own bounded, atomic transaction
    ///   ([`AnalysisHost::preload_project`]), so its cost is the budget the
    ///   client configured and its result is the honest
    ///   [`InputCompleteness`] the report reads.
    ///
    /// The once-per-revision bound is what keeps a degraded project — whose
    /// completeness a load cannot restore, because the held events are still
    /// unapplied — from re-reading on every pull: only
    /// `arkts/reloadProject` clears that state, and the pulls in between are
    /// answered from whatever the one attempt published.
    fn prepare_workspace_diagnostics(&mut self) -> PreparationOutcome {
        // A build already in flight — the stepped reload build — is the one to
        // wait for, not one to start beside. Two cursors would plan
        // from two overlay snapshots and the later publication would put the
        // older plan back. The pull is answered from whatever the build
        // publishes, and the pull's own completeness says whether that table is
        // the whole project.
        if self.project.host.build_in_flight() {
            return PreparationOutcome::Deferred(PreparationWait::Inputs(BuildKind::Project));
        }
        let revision = self.project.host.revision();
        if self.project.workspace_prepare_revision == Some(revision) {
            return PreparationOutcome::Ready;
        }
        let snapshot = self.project.host.snapshot();
        let held = self
            .project
            .project_targets
            .as_ref()
            .is_some_and(|targets| !targets.is_empty());
        if held && snapshot.project_inputs_complete() {
            // The held enumeration still describes the table the host answers
            // from, so nothing is owed.
            self.project.workspace_prepare_revision = Some(revision);
            return PreparationOutcome::Ready;
        }
        // the preload runs in the background. `project_targets` is
        // refreshed from the load the build publishes, and the pull is answered
        // when that generation is published.
        if !self.project.host.project_preparation_owed() {
            // The one attempt this revision gets has already run: the pull is
            // answered from what it published, and its own completeness decides
            // what the report may claim.
            self.project.workspace_prepare_revision = Some(revision);
            return PreparationOutcome::Ready;
        }
        self.prepare_project(Vec::new())
    }

    /// Demand a whole-project preparation, anchored at `seeds`.
    ///
    /// The background replacement of `AnalysisHost::prepare_project_answer`: the
    /// published table is checked first (nothing owed → `Ready`), a stepped
    /// build already in flight is **waited for** rather than superseded, and
    /// everything else starts or joins one background project build.
    fn prepare_project(&mut self, seeds: Vec<PathBuf>) -> PreparationOutcome {
        if !self.project.host.project_preparation_owed() {
            return PreparationOutcome::Ready;
        }
        if self.project.host.build_in_flight() {
            // Criterion 2 of: a navigation request must not abandon
            // the shared build and synchronously re-walk. The stepped build is
            // already gathering the generation this request needs, so the
            // request waits for its terminal publication — which sets
            // `preparation.release` — and is answered from it.
            return PreparationOutcome::Deferred(PreparationWait::Inputs(BuildKind::Project));
        }
        self.begin_preparation(BuildKind::Project, seeds)
    }

    fn prepare_member_candidates(
        &mut self,
        pool: &TaskPool,
        autonomous: bool,
    ) -> PreparationOutcome {
        let snapshot = self.project.host.snapshot();
        let revision = snapshot.revision;
        if self.project.preparation.candidates.is_some() {
            return PreparationOutcome::Deferred(PreparationWait::MemberCandidates);
        }
        if self.project.preparation.candidate_attempt == Some(revision) {
            return PreparationOutcome::Ready;
        }
        self.project.preparation.candidate_attempt = Some(revision);
        self.project.preparation.candidate_outcome = None;
        let cancellation = crate::cancel::CancelToken::new();
        let snapshot = snapshot.with_cancellation(cancellation.clone());
        let current = Arc::clone(&self.project.current_revision);
        let shutdown = self.project.sdk_warmup.cancellation_token();
        let (done, completion) = crossbeam_channel::bounded(1);
        let evicted = done.clone();
        self.project.preparation.candidates = Some(CandidatePreparation {
            completion,
            autonomous,
            cancellation,
            terminal: std::cell::Cell::new(None),
            deadline: self.now().saturating_add(CANDIDATE_PREPARATION_WAIT_MS),
        });
        let _ = pool.spawn(
            JobClass::Background,
            move || {
                let usable = snapshot
                    .member_candidate_cell()
                    .prepare_generation(&snapshot, || {
                        !shutdown.is_cancelled() && current.load(Ordering::Acquire) == revision
                    });
                let outcome = if snapshot.cancelled()
                    || shutdown.is_cancelled()
                    || current.load(Ordering::Acquire) != revision
                {
                    CandidateSettlement::CancelledOrStale
                } else if usable {
                    CandidateSettlement::Prepared
                } else {
                    CandidateSettlement::Unavailable
                };
                let _ = done.send(outcome);
            },
            move || {
                let _ = evicted.send(CandidateSettlement::Evicted);
            },
        );
        PreparationOutcome::Deferred(PreparationWait::MemberCandidates)
    }

    fn sdk_warmup_pending(&self) -> bool {
        let candidates_owed = self.project.preparation.candidates.is_none()
            && self.project.preparation.candidate_attempt != Some(self.project.host.revision());
        !self.project.host.build_in_flight()
            && self.project.preparation.running.is_none()
            && (candidates_owed
                || (!self.project.host.import_surface_attempted()
                    && self
                        .project
                        .sdk_warmup
                        .pending(&self.project.host.snapshot())))
    }

    fn startup_import_surface_owed(&self) -> bool {
        self.project
            .preparation
            .running
            .as_ref()
            .is_some_and(|build| build.kind() == BuildKind::StartupImportSurface)
            || (!self.project.host.import_surface_attempted()
                && self.project.host.has_import_surface_to_load())
    }

    /// After the project publication, prepare SDK/package inputs even when
    /// the client sends nothing. This joins the ordinary preparation slot.
    fn start_sdk_warmup(&mut self, pool: &TaskPool) {
        if !self.project.host.build_in_flight()
            && self.project.preparation.running.is_none()
            && (!self.project.host.has_import_surface_to_load()
                || self.project.host.import_surface_attempted()
                || !self
                    .project
                    .sdk_warmup
                    .pending(&self.project.host.snapshot()))
        {
            self.prepare_member_candidates(pool, true);
        }
        if self.project.host.build_in_flight()
            || self.project.preparation.running.is_some()
            || self.project.host.import_surface_attempted()
        {
            return;
        }
        if self.project.sdk_warmup.claim(&self.project.host.snapshot())
            && self.project.host.has_import_surface_to_load()
        {
            self.begin_preparation(BuildKind::StartupImportSurface, Vec::new());
        }
    }

    /// Demand an import-surface preparation for `anchor`: the
    /// background replacement of `AnalysisHost::prepare_import_surface`.
    fn prepare_import_surface(&mut self, anchor: &Path) -> PreparationOutcome {
        let Some(seeds) = self.project.host.import_surface_seeds(anchor) else {
            return PreparationOutcome::Ready;
        };
        if self.project.host.build_in_flight() {
            return PreparationOutcome::Deferred(PreparationWait::Inputs(BuildKind::Project));
        }
        self.begin_preparation(BuildKind::ImportSurface, seeds)
    }

    /// Start a background build of `kind`, or join the one already running
    ///
    /// One build runs at a time and its plan is taken **once**, when it starts;
    /// a demand that arrives while it runs waits for the same publication. That
    /// is the coalescing the acceptance criteria ask for: N requests for one
    /// generation produce one load, not N.
    fn begin_preparation(&mut self, kind: BuildKind, seeds: Vec<PathBuf>) -> PreparationOutcome {
        if let Some(running) = &self.project.preparation.running {
            // Either the same kind (join it) or the other one (wait; the
            // re-dispatch after it settles asks for this kind again and starts it
            // then). Reading one kind at a time is what keeps a project walk and
            // an SDK sweep from interleaving two plans over the same inputs.
            return PreparationOutcome::Deferred(PreparationWait::Inputs(running.kind()));
        }
        let plan = match self.project.host.background_build_plan(kind, seeds) {
            Ok(plan) => plan,
            Err(error) => return PreparationOutcome::Refused(error),
        };
        self.project.preparation.running = Some(BackgroundBuild::spawn(plan));
        self.project.preparation.builds += 1;
        PreparationOutcome::Deferred(PreparationWait::Inputs(kind))
    }

    /// Park one request until the build it needs settles.
    fn defer_request(&mut self, message: Message, claim: AnswerClaim, kind: PreparationWait) {
        self.project.preparation.deferrals += 1;
        self.project.preparation.deferred.push(DeferredRequest {
            message,
            claim,
            kind,
        });
    }

    /// Whether the loop has a preparation step to run **now**: a finished build
    /// to publish, or waiters a settled build released.
    ///
    /// A build that is still reading is not "due": it is waited for through
    /// [`preparation_deadline`](Self::preparation_deadline), so the loop keeps
    /// taking messages instead of spinning on a poll. A build whose worker
    /// **failed** is settled too: the loop must reach the failure
    /// on its own turn rather than only on a poll tick, or a waiters' answer
    /// would depend on when the clock next fires.
    fn preparation_ready(&self) -> bool {
        self.project.preparation.release
            || self
                .project
                .preparation
                .candidates
                .as_ref()
                .is_some_and(|job| job.settlement(self.now()).is_some())
            || self
                .project
                .preparation
                .running
                .as_ref()
                .is_some_and(BackgroundBuild::is_settled)
    }

    /// The tick the loop next polls a running background build on.
    ///
    /// Armed lazily and cleared by the poll, exactly like
    /// [`build_deadline`](Self::build_deadline): the interval must not slide
    /// forward under message traffic, or a busy session would never poll, and a
    /// poll that found nothing must not leave the deadline due (which would spin
    /// the loop).
    fn preparation_deadline(&mut self) -> Option<WatchTick> {
        if self.project.preparation.running.is_none()
            && self.project.preparation.candidates.is_none()
        {
            self.project.preparation.poll = None;
            return None;
        }
        if self.project.preparation.poll.is_none() {
            self.project.preparation.poll = Some(self.now().saturating_add(self.build_tick));
        }
        self.project.preparation.poll.map(|poll| {
            self.project
                .preparation
                .candidates
                .as_ref()
                .map_or(poll, |job| poll.min(job.deadline))
        })
    }

    /// Publish a finished background build and re-dispatch the requests that
    /// waited for it.
    ///
    /// Runs inside the loop's state-owner boundary: the publication is a host
    /// mutation and the release is a dispatch. A build whose worker **failed**
    ///  is settled here too, and takes the one other terminal shape:
    /// its waiters are refused rather than re-dispatched, because there is no
    /// new generation to answer them from — and a failed build must not be
    /// retried by the state owner on the strength of its own failure.
    fn settle_preparation(
        &mut self,
        connection: &Connection,
        cancels: &Cancellation,
        pool: &TaskPool,
        handlers: &[Box<dyn RequestHandler>],
    ) -> anyhow::Result<()> {
        // The poll that brought the loop here is spent either way, so the next
        // deadline arms a fresh interval (the `build_deadline` rule).
        self.project.preparation.poll = None;
        if let Some(outcome) = self
            .project
            .preparation
            .candidates
            .as_ref()
            .and_then(|job| job.settlement(self.now()))
        {
            let autonomous = self
                .project
                .preparation
                .candidates
                .as_ref()
                .is_some_and(|job| job.autonomous);
            self.project.preparation.candidates = None;
            self.project.preparation.release = true;
            self.project.preparation.candidate_outcome = Some(outcome);
            #[cfg(debug_assertions)]
            if let Some(tap) = &self.stage_tap {
                let snapshot = self.project.host.snapshot();
                let stats = snapshot.member_candidate_stats();
                let temperature = if self.project.host.project_inputs_complete() {
                    "hot"
                } else {
                    "cold"
                };
                let mut fields = crate::trace::record::stage_with_context(
                    "candidate_preparation",
                    &serde_json::Value::Null,
                    &crate::trace::record::StageContext {
                        method: "textDocument/references",
                        revision: self
                            .project
                            .preparation
                            .candidate_attempt
                            .unwrap_or(snapshot.revision),
                        queue_depth: pool.pending_counter().load(Ordering::Acquire),
                        class: Some("background"),
                        temperature: Some(temperature),
                        gate: None,
                    },
                );
                fields.insert(
                    "outcome".to_owned(),
                    serde_json::json!(format!("{outcome:?}")),
                );
                fields.insert("session_work".to_owned(), serde_json::json!(stats));
                fields.insert(
                    "gauges".to_owned(),
                    serde_json::json!({
                        "resident_bytes": stats.resident_bytes,
                        "spelling_cache_bytes": stats.spelling_cache_bytes,
                        "resident_files": stats.resident_files,
                        "resident_names": stats.resident_names,
                        "pinned_text_bytes": stats.pinned_text_bytes,
                        "in_flight_bytes": stats.in_flight_bytes,
                        "preparation_peak_bytes": stats.preparation_peak_bytes,
                    }),
                );
                tap.record(fields);
            }
            if !autonomous
                && !matches!(
                    outcome,
                    CandidateSettlement::Prepared | CandidateSettlement::CancelledOrStale
                )
            {
                trace(
                    &self.trace,
                    format!(
                        "member candidate preparation settled: {outcome:?}; using the exact fallback"
                    ),
                );
            }
        }
        let settlement = self
            .project
            .preparation
            .running
            .as_ref()
            .map(BackgroundBuild::try_settle);
        match settlement {
            // No build to settle. The release flag still runs below: a stepped
            // build's terminal step sets it without a background build.
            None => {}
            Some(BuildSettlement::Running) => {}
            Some(BuildSettlement::Finished(outcome)) => {
                // A build whose every waiter was cancelled is **not published**:
                // the loader reports a cancelled walk as truncated, and publishing
                // that would move the served generation to `Failed` for a request
                // nobody is waiting for. The state keeps the generation it had, the
                // same rule `abandon_project_build` follows.
                let cancelled = self
                    .project
                    .preparation
                    .running
                    .as_ref()
                    .is_some_and(BackgroundBuild::is_cancelled);
                let startup_surface = outcome.kind == BuildKind::StartupImportSurface;
                let mut release_waiters = true;
                self.project.preparation.running = None;
                if cancelled {
                    trace(
                        &self.trace,
                        "the background preparation was cancelled before it finished; nothing was \
                         published and the generation the session serves is unchanged"
                            .to_string(),
                    );
                } else {
                    #[cfg(debug_assertions)]
                    let publication_temperature = if self.project.host.project_inputs_complete() {
                        "hot"
                    } else {
                        "cold"
                    };
                    #[cfg(debug_assertions)]
                    self.record_publication_stage("publish_start", publication_temperature);
                    match self.project.host.publish_background_build(*outcome) {
                        BuildPublication::Published {
                            moved,
                            dropped,
                            targets,
                            report,
                        } => {
                            self.note_project_targets(targets);
                            if moved {
                                // Load preparation is not an input commit, so this is
                                // the bare revision move: the client is not asked to
                                // re-pull right after it pulled.
                                self.publish_revision();
                            }
                            if !startup_surface {
                                self.refresh_persistent_index();
                            }
                            #[cfg(debug_assertions)]
                            self.record_publication_stage("publish_end", publication_temperature);
                            trace(&self.trace, preparation_trace(dropped, &report));
                            if startup_surface {
                                let complete = dropped == 0
                                    && !report.truncated
                                    && report.failures.is_empty()
                                    && !report.ambient_incomplete;
                                self.project.sdk_warmup.warm_catalog(
                                    pool,
                                    self.project.host.snapshot(),
                                    Arc::clone(&self.project.current_revision),
                                    self.trace.clone(),
                                    complete,
                                );
                            }
                        }
                        BuildPublication::Discarded { reason } => {
                            trace(
                                &self.trace,
                                format!(
                                    "the background preparation was discarded: {reason}; the session \
                                     answers the requests that waited for it from the generation it \
                                     still serves"
                                ),
                            );
                        }
                        BuildPublication::Refused(error) => {
                            release_waiters = false;
                            self.fail_preparation(
                                connection,
                                cancels,
                                &BuildFailure::AdmissionRefused { error },
                            );
                        }
                    }
                }
                if startup_surface {
                    self.refresh_persistent_index();
                }
                if release_waiters {
                    self.project.preparation.release = true;
                }
            }
            Some(BuildSettlement::Failed(failure)) => {
                // The build is over: the session must not keep it as "running",
                // which is exactly the state that would strand every prepared
                // request behind it.
                let startup_surface = self
                    .project
                    .preparation
                    .running
                    .take()
                    .is_some_and(|build| build.kind() == BuildKind::StartupImportSurface);
                if startup_surface {
                    self.refresh_persistent_index();
                }
                self.fail_preparation(connection, cancels, &failure);
            }
        }
        if std::mem::take(&mut self.project.preparation.release) {
            self.release_deferred(connection, cancels, pool, handlers)?;
        }
        Ok(())
    }

    /// Take the target enumeration a publication carried, when it carried one
    ///
    /// Only a **project** build publishes one: an import-surface build carries
    /// `None` and leaves the held list alone, while a project build carries
    /// `Some`, **including an empty enumeration**, which replaces the previous
    /// generation's list. Ignoring an empty one is the bug this fixes: the pull
    /// would keep planning over targets the project no longer has.
    fn note_project_targets(&mut self, targets: Option<Vec<PathBuf>>) {
        if let Some(targets) = targets {
            self.project.project_targets = Some(targets);
        }
    }

    /// Answer every request waiting on a build that failed.
    ///
    /// A failed build has no generation to publish, so its waiters are refused
    /// — **exactly once each**, through the claim that owns the answer — with a
    /// refusal that says the build failed. They are deliberately *not*
    /// re-dispatched: a re-dispatch would demand the same preparation again and
    /// the state owner would start another build nobody asked for, which is the
    /// infinite retry a failure must not become. The next client request is what
    /// starts a new build, and it is free to succeed.
    ///
    /// A waiter the client cancelled while it waited is answered
    /// `RequestCanceled`, exactly as [`release_deferred`](Self::release_deferred)
    /// answers it: the build's failure is not the cancellation's answer.
    fn fail_preparation(
        &mut self,
        connection: &Connection,
        cancels: &Cancellation,
        failure: &BuildFailure,
    ) {
        let reason = preparation_failure_reason(failure);
        trace(&self.trace, preparation_failure_trace(failure));
        for mut request in std::mem::take(&mut self.project.preparation.deferred) {
            let id = request.claim.id().clone();
            let response = if cancels.is_cancelled(&id) {
                request
                    .claim
                    .answer_refused(ErrorCode::RequestCanceled, "request cancelled")
            } else {
                request
                    .claim
                    .answer_refused(ErrorCode::RequestFailed, &reason)
            };
            let _ = connection.sender.send(Message::Response(response));
        }
    }

    /// Re-dispatch every request whose inputs a settled generation made
    /// available.
    ///
    /// A request that still needs preparation defers again — its own gate
    /// decides — and the host's once-per-revision bounds are what stop that from
    /// being a loop: a kind that already ran at this revision answers `Ready`,
    /// and the capability answers honestly from what is published.
    fn release_deferred(
        &mut self,
        connection: &Connection,
        cancels: &Cancellation,
        pool: &TaskPool,
        handlers: &[Box<dyn RequestHandler>],
    ) -> anyhow::Result<()> {
        let owner = self.project.current_revision.clone();
        let waiting = std::mem::take(&mut self.project.preparation.deferred);
        for mut request in waiting {
            let id = request.claim.id().clone();
            if cancels.is_cancelled(&id) {
                // The client asked for exactly this terminal state while the
                // request waited; answering it here keeps the answer prompt
                // rather than making it wait for a build it no longer wants.
                let response = request
                    .claim
                    .answer_refused(ErrorCode::RequestCanceled, "request cancelled");
                let _ = connection.sender.send(Message::Response(response));
                continue;
            }
            let mut claim = Some(request.claim);
            let exit = handle_message(
                connection,
                self,
                cancels,
                pool,
                handlers,
                request.message,
                &mut claim,
            )?;
            if !Arc::ptr_eq(&self.project.current_revision, &owner)
                && let Some(index) = self
                    .parked_projects
                    .iter()
                    .position(|project| Arc::ptr_eq(&project.current_revision, &owner))
            {
                std::mem::swap(&mut self.project, &mut self.parked_projects[index]);
            }
            debug_assert!(
                !exit,
                "a deferred request is a request, never the exit notification"
            );
            // A handler that deferred it again parked its claim in
            // `self.project.preparation.deferred` itself; one that answered took it.
        }
        Ok(())
    }

    /// Answer a deferred request the client cancelled while it waited
    fn cancel_deferred(&mut self, connection: &Connection, id: &RequestId) {
        let Some(position) = self
            .project
            .preparation
            .deferred
            .iter()
            .position(|request| request.claim.id() == id)
        else {
            return;
        };
        let mut request = self.project.preparation.deferred.remove(position);
        let response = request
            .claim
            .answer_refused(ErrorCode::RequestCanceled, "request cancelled");
        let _ = connection.sender.send(Message::Response(response));
        self.stop_unclaimed_build();
    }

    /// Answer every request still waiting for a preparation the session will
    /// never finish, and stop the build behind them.
    fn abandon_deferred(&mut self, connection: &Connection) {
        self.abandon_deferred_because(
            connection,
            "the server shut down before the inputs this request needs could be prepared",
        );
    }

    /// Release requests waiting on a project's background preparation with the
    /// reason that ended it (unload, retirement, shutdown). The work itself is
    /// cancelled in both cases; only the answer's cause differs.
    fn abandon_deferred_because(&mut self, connection: &Connection, reason: &str) {
        self.project.sdk_warmup.cancel();
        self.project.preparation.candidates = None;
        for mut request in std::mem::take(&mut self.project.preparation.deferred) {
            let response = request
                .claim
                .answer_refused(ErrorCode::RequestFailed, reason);
            let _ = connection.sender.send(Message::Response(response));
        }
        // Dropping the handle cancels the worker: its next loader checkpoint
        // stops the walk, and its outcome finds no receiver.
        self.project.preparation.running = None;
    }

    /// Cancel a running build whose every waiter is gone.
    ///
    /// A shared build belongs to the requests waiting for it: when the last one
    /// is cancelled, continuing to read is work nobody asked for. A build that
    /// still has a waiter of its kind is left alone — a single request must
    /// never cancel a build another request is waiting on.
    fn stop_unclaimed_build(&mut self) {
        if let Some(job) = &self.project.preparation.candidates
            && !job.autonomous
            && !self
                .project
                .preparation
                .deferred
                .iter()
                .any(|request| request.kind == PreparationWait::MemberCandidates)
        {
            job.cancellation.cancel();
        }
        let Some(running) = &self.project.preparation.running else {
            return;
        };
        let kind = running.kind();
        if kind == BuildKind::StartupImportSurface {
            return;
        }
        let claimed = self
            .project
            .preparation
            .deferred
            .iter()
            .any(|request| request.kind == PreparationWait::Inputs(kind));
        if !claimed {
            running.cancel();
        }
    }

    /// The tick the watcher policy's deadline is due, if one is armed.
    fn watcher_deadline(&self) -> Option<WatchTick> {
        self.project.watcher.deadline()
    }

    /// The tick the in-flight project build is next advanced on, arming it on
    /// first sight.
    ///
    /// Armed only while a build is in flight: no build, no wait to take. Armed
    /// **once** per tick rather than recomputed as `now + interval` on every
    /// call, because the interval must not slide forward under message traffic
    /// the loop handles without advancing the build — the
    /// `workspace/didChangeWatchedFiles` branch only enqueues and starts the
    /// next iteration, so a sliding deadline could be postponed forever by a
    /// client that only sends watcher events.
    /// [`advance_project_build_tick`](Self::advance_project_build_tick)
    /// clears it, which is what re-arms the interval.
    fn build_deadline(&mut self) -> Option<WatchTick> {
        if !self.project.host.build_in_flight() {
            self.project.build_deadline = None;
            return None;
        }
        if self.project.build_deadline.is_none() {
            self.project.build_deadline = Some(self.now().saturating_add(self.build_tick));
        }
        self.project.build_deadline
    }

    /// The clock's current tick.
    fn now(&self) -> WatchTick {
        self.clock.now()
    }

    /// The tick the next periodic memory sample runs on, if sampling is on.
    ///
    /// Armed lazily, exactly like [`build_deadline`](Self::build_deadline) and
    /// for the same reason: the interval must not slide forward while messages
    /// arrive, or a busy session would never sample. `None` when no sampler
    /// exists, which is the only state in which the loop owns no memory-stats
    /// wait at all.
    fn metrics_deadline(&mut self) -> Option<WatchTick> {
        if self.metrics_sampler.is_none() {
            self.metrics_deadline = None;
            return None;
        }
        if self.metrics_deadline.is_none() {
            self.metrics_deadline = Some(self.now().saturating_add(self.metrics_tick));
        }
        self.metrics_deadline
    }

    /// The session-owned readings the runtime-statistics document needs
    /// the persistent index's copied stats and the last
    /// workspace pull's scope.
    ///
    /// Both are O(1) copies. A poisoned publication lock means a pull panicked
    /// on its worker; the statistics still answer, reporting the diagnostics
    /// section unavailable rather than panicking on the state-owner thread — a
    /// measurement must never become a new failure.
    fn session_readings(&self) -> crate::metrics::collect::SessionReadings {
        crate::metrics::collect::SessionReadings {
            index: self
                .project
                .persistent_index
                .as_ref()
                .map(|index| index.stats()),
            outcomes: Some(self.outcomes.snapshot()),
            diagnostics: self
                .project
                .workspace_publication
                .lock()
                .ok()
                .and_then(|publication| publication.scope),
        }
    }

    /// The process-scope reader this session installed, or the library's
    /// standard one.
    ///
    /// The final binary owns the platform's foreign calls, so the reader is a
    /// configuration input rather than a call this crate makes (see
    /// [`crate::metrics::proc`]).
    fn process_reader(&self) -> &dyn crate::metrics::proc::ProcessReader {
        self.config.process_reader().unwrap_or(
            &crate::metrics::proc::STD_PROCESS_READER as &dyn crate::metrics::proc::ProcessReader,
        )
    }

    /// Whether the next sample's tick has come due.
    fn metrics_due(&self) -> bool {
        self.metrics_deadline
            .is_some_and(|deadline| self.now() >= deadline)
    }

    /// Collect one document and hand it to the sampler.
    ///
    /// The collection runs here, on the state-owner thread, because the host is
    /// not `Sync`; the sampler worker owns only serialization and the sink
    /// write, so a slow or broken sink can never delay a message. Nothing here
    /// can change an answer: the reads are the owning modules' own accounting
    /// (see [`crate::metrics`]), and a refused or dropped sample is counted by
    /// the sampler, never returned as a session error.
    ///
    /// The level is the session's configured level, so a periodic sample is
    /// never deeper than the operator asked for.
    ///
    /// The same tick carries the refresh-reason observation: it is
    /// read here, on the session's own observability cadence, so a session that
    /// never asked for a level reports nothing and no second timer, worker or
    /// sink exists for it. One bounded line per interval says which commits
    /// asked for a refresh, how they were answered, and how many diagnostic
    /// pulls the client sent beside them — which is what separates client
    /// self-polling (pulls rising, requests flat) from a refresh loop.
    fn emit_metrics(&mut self, pool: &TaskPool) {
        let Some(sampler) = &self.metrics_sampler else {
            self.metrics_deadline = None;
            return;
        };
        let level = self.config.memory_stats().level();
        let gauges = pool.stats();
        let stats = crate::metrics::collect::read_with_session(
            level,
            &self.project.host,
            crate::metrics::collect::RequestGauges::new(
                gauges.workers,
                gauges.pending,
                gauges.running,
            ),
            self.process_reader(),
            crate::metrics::now_millis(),
            self.session_readings(),
        );
        let _ = sampler.submit(stats);
        self.metrics_deadline = None;
        log_observation(&self.trace, self.diagnostic_refresh.observation().summary());
    }

    /// Answer `arkts/runtimeStats`: one explicit document, at `level` when the
    /// request names one and at the session's level otherwise.
    ///
    /// This is the deep-snapshot entry asks for: it is a request of
    /// its own, never work added to another request's path, and it is
    /// **read-only** — it does not arm, reset or advance the periodic sampler,
    /// and requesting `deep` does not change what later periodic samples read.
    ///
    /// `off` is an accepted argument and answers the contract's `off` document
    /// (every field `unavailable` with the reason that nothing was read): it is
    /// the definition of what a session at `off` would report, stated once in
    /// [`crate::metrics::collect::read`] rather than re-created by a caller.
    fn runtime_stats_response(
        &mut self,
        pool: &TaskPool,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let requested = match params {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let object = value.as_object().ok_or_else(|| {
                    "params must be an object like {\"level\": \"deep\"}".to_owned()
                })?;
                match object.get("level") {
                    None => None,
                    Some(serde_json::Value::String(level)) => Some(
                        crate::metrics::Level::parse_request(level)
                            .map_err(|error| error.to_string())?,
                    ),
                    Some(other) => {
                        return Err(format!("level must be a string, not {other}"));
                    }
                }
            }
        };
        let level = match requested {
            Some(level) => level,
            None => {
                let configured = self.config.memory_stats().level();
                if configured == crate::metrics::Level::Off {
                    // An explicit request is always allowed, even when periodic
                    // sampling is off: that is the point of an on-demand
                    // snapshot. It reads at `basic` unless it asked for more.
                    crate::metrics::Level::Basic
                } else {
                    configured
                }
            }
        };
        let gauges = pool.stats();
        let stats = crate::metrics::collect::read_with_session(
            level,
            &self.project.host,
            crate::metrics::collect::RequestGauges::new(
                gauges.workers,
                gauges.pending,
                gauges.running,
            ),
            self.process_reader(),
            crate::metrics::now_millis(),
            self.session_readings(),
        );
        let mut value = serde_json::to_value(&stats)
            .map_err(|error| format!("the snapshot did not serialize: {error}"))?;
        if let Some(object) = value.as_object_mut() {
            let snapshot = self.project.host.snapshot();
            let shared_inputs = self.shared_inputs.stats();
            let private_inputs = self.private_input_budget.stats();
            let semantic = snapshot.semantic_cache().stats();
            let inference = snapshot.inference_memo().stats();
            let member_candidates = snapshot.member_candidate_stats();
            let parse_cache_bytes = std::iter::once(&self.project)
                .chain(&self.parked_projects)
                .map(|project| project.host.snapshot().parse_cache().resident_bytes())
                .sum::<usize>();
            let member_candidates_bytes = std::iter::once(&self.project)
                .chain(&self.parked_projects)
                .map(|project| {
                    let stats = project.host.snapshot().member_candidate_stats();
                    stats.accounted_partition_bytes()
                })
                .sum::<usize>();
            let mut module_loads = crate::analysis::module_graph::ModuleLoadCacheStats::default();
            for project in std::iter::once(&self.project).chain(&self.parked_projects) {
                let current = project.host.module_load_cache_stats();
                module_loads.entries = module_loads.entries.saturating_add(current.entries);
                module_loads.views = module_loads.views.saturating_add(current.views);
                module_loads.resident_bytes = module_loads
                    .resident_bytes
                    .saturating_add(current.resident_bytes);
                module_loads.budget_bytes = module_loads
                    .budget_bytes
                    .saturating_add(current.budget_bytes);
                module_loads.hits = module_loads.hits.saturating_add(current.hits);
                module_loads.misses = module_loads.misses.saturating_add(current.misses);
                module_loads.evictions = module_loads.evictions.saturating_add(current.evictions);
                module_loads.rejected_admissions = module_loads
                    .rejected_admissions
                    .saturating_add(current.rejected_admissions);
            }
            let mut memory = self.config.memory_budget().as_json();
            memory["resident"] = serde_json::json!({
                "sharedInputsBytes": shared_inputs.cache_owned_bytes,
                "privateInputsBytes": private_inputs.active_input_bytes,
                "parseCacheBytes": parse_cache_bytes,
                "semanticCacheBytes": semantic.resident_bytes,
                "inferenceMemoBytes": inference.retained_bytes,
                "memberCandidatesBytes": member_candidates_bytes,
                "moduleLoadsBytes": module_loads.resident_bytes,
            });
            let violations = self
                .config
                .memory_budget()
                .partition_violations([
                    ("sharedInputsBytes", shared_inputs.cache_owned_bytes),
                    ("privateInputsBytes", private_inputs.active_input_bytes),
                    ("parseCacheBytes", parse_cache_bytes),
                    ("semanticCacheBytes", semantic.resident_bytes),
                    ("inferenceMemoBytes", inference.retained_bytes),
                    ("memberCandidatesBytes", member_candidates_bytes),
                    ("moduleLoadsBytes", module_loads.resident_bytes),
                ])
                .into_iter()
                .map(|violation| {
                    serde_json::json!({
                        "partition": violation.partition,
                        "residentBytes": violation.resident_bytes,
                        "limitBytes": violation.limit_bytes,
                    })
                })
                .collect::<Vec<_>>();
            memory["residentAccounting"] = serde_json::json!({
                "additive": false,
                "reason": "parse results and input text can be retained by more than one cache owner; the resident readings diagnose each owner and are not summed as an RSS figure",
                "partitionViolations": violations,
                "projectSlots": self.parked_projects.len().saturating_add(1),
                "hardCap": {
                    "kind": "accounted-cache-admission",
                    "includesRss": false,
                    "excludes": [
                        "mappedFiles",
                        "allocatorMetadata",
                        "parserTemporaries",
                        "derivedIndexesWithoutByteAccounting"
                    ]
                }
            });
            memory["sessionCount"] = serde_json::json!(1);
            memory["moduleLoads"] = serde_json::json!({
                "entries": module_loads.entries,
                "views": module_loads.views,
                "residentBytes": module_loads.resident_bytes,
                "budgetBytes": module_loads.budget_bytes,
                "hits": module_loads.hits,
                "misses": module_loads.misses,
                "evictions": module_loads.evictions,
                "rejectedAdmissions": module_loads.rejected_admissions,
            });
            memory["privateInputsPerSessionBytes"] =
                serde_json::json!(self.config.memory_budget().private_inputs_bytes());
            let mut member_candidates_json = serde_json::json!({
                "budgetBytes": member_candidates.budget_bytes,
                "firstPreparations": member_candidates.first_preparations,
                "incrementalMaintenances": member_candidates.incremental_maintenances,
                "maintenanceFilesInspected": member_candidates.maintenance_files_inspected,
                "maintenanceFilesRelexed": member_candidates.maintenance_files_relexed,
                "maintenanceBytesRelexed": member_candidates.maintenance_bytes_relexed,
                "lookups": member_candidates.lookups,
                "cacheMisses": member_candidates.cache_misses,
                "conservativeFallbacks": member_candidates.conservative_fallbacks,
                "candidateEntriesVisited": member_candidates.candidate_entries_visited,
                "pathsMaterialized": member_candidates.paths_materialized,
                "queryTextBytes": member_candidates.query_text_bytes,
                "queryLexFiles": member_candidates.query_lex_files,
                "queryLexBytes": member_candidates.query_lex_bytes,
                "residentBytes": member_candidates.resident_bytes,
                "pinnedTextBytes": member_candidates.pinned_text_bytes,
                "residentFiles": member_candidates.resident_files,
                "residentNames": member_candidates.resident_names,
                "spellingCacheBytes": member_candidates.spelling_cache_bytes,
                "spellingCacheHits": member_candidates.spelling_cache_hits,
                "spellingCacheMisses": member_candidates.spelling_cache_misses,
            });
            member_candidates_json["maintenanceFilesRemoved"] =
                serde_json::json!(member_candidates.maintenance_files_removed);
            member_candidates_json["disabledLookups"] =
                serde_json::json!(member_candidates.disabled_lookups);
            member_candidates_json["budgetFallbacks"] =
                serde_json::json!(member_candidates.budget_fallbacks);
            member_candidates_json["incompleteTables"] =
                serde_json::json!(member_candidates.incomplete_tables);
            member_candidates_json["inFlightBytes"] =
                serde_json::json!(member_candidates.in_flight_bytes);
            member_candidates_json["preparationPeakBytes"] =
                serde_json::json!(member_candidates.preparation_peak_bytes);
            member_candidates_json["memberReferenceCache"] = serde_json::json!({
                "hits": member_candidates.member_reference_cache_hits,
                "misses": member_candidates.member_reference_cache_misses,
                "entries": member_candidates.member_reference_cache_entries,
                "residentBytes": member_candidates.member_reference_cache_bytes,
                "evictions": member_candidates.member_reference_cache_evictions,
                "rejectedAdmissions": member_candidates.member_reference_cache_rejected_admissions,
                "viewRejections": member_candidates.member_reference_cache_view_rejections,
                "inserts": member_candidates.member_reference_cache_inserts,
                "revisionReuses": member_candidates.member_reference_cache_revision_reuses,
            });
            member_candidates_json["intrinsicReferenceCache"] = serde_json::json!({
                "hits": member_candidates.intrinsic_reference_cache_hits,
                "misses": member_candidates.intrinsic_reference_cache_misses,
                "viewRejections": member_candidates.intrinsic_reference_cache_view_rejections,
                "inserts": member_candidates.intrinsic_reference_cache_inserts,
                "revisionReuses": member_candidates.intrinsic_reference_cache_revision_reuses,
                "rejectedAdmissions": member_candidates.exact_reference_cache_rejected_admissions,
            });
            member_candidates_json["documentation"] = serde_json::json!({
                "surfaceFiles": member_candidates.documentation_surface_files,
                "surfaceBytes": member_candidates.documentation_surface_bytes,
                "cacheHits": member_candidates.documentation_cache_hits,
                "cacheMisses": member_candidates.documentation_cache_misses,
                "indexInserts": member_candidates.documentation_index_inserts,
                "indexEvictions": member_candidates.documentation_index_evictions,
                "selectedCandidates": member_candidates.documentation_selected_candidates,
                "typeIndexFiles": member_candidates.jsdoc_type_index_files,
                "typeIndexIdentifiers": member_candidates.jsdoc_type_index_identifiers,
                "typeCandidateCacheHits": member_candidates.jsdoc_type_candidate_cache_hits,
                "typeCandidateCacheMisses": member_candidates.jsdoc_type_candidate_cache_misses,
                "typeSelectedCandidates": member_candidates.jsdoc_type_selected_candidates,
                "typeResidentBytes": member_candidates.jsdoc_type_resident_bytes,
            });
            member_candidates_json["ambientSpelling"] = serde_json::json!({
                "surfaceFiles": member_candidates.ambient_spelling_surface_files,
                "surfaceBytes": member_candidates.ambient_spelling_surface_bytes,
                "cacheHits": member_candidates.ambient_spelling_cache_hits,
                "cacheMisses": member_candidates.ambient_spelling_cache_misses,
                "selectedCandidates": member_candidates.ambient_spelling_selected_candidates,
            });
            memory["memberCandidates"] = member_candidates_json;
            object.insert("memoryBudget".to_owned(), memory);
        }
        Ok(value)
    }

    /// Whether the watcher deadline has come due.
    fn watcher_due(&self) -> bool {
        self.project.watcher.is_due(self.now())
    }

    /// Feed one `workspace/didChangeWatchedFiles` notification into the policy
    /// and apply whatever it released.
    ///
    /// The enqueue itself never touches the host: only the flushes it returns
    /// (a hard-cap overflow) and the one degradation transition do.
    fn enqueue_watched(
        &mut self,
        connection: &Connection,
        notification: &lsp_server::Notification,
    ) {
        let changes: Vec<_> = watched_notification_changes(&self.trace, notification)
            .into_iter()
            .map(|change| WatchedChange::new(self.observed_path(&change.path), change.kind))
            .filter(|change| self.project_watches(&change.path))
            .collect();
        let outcome = self.project.watcher.enqueue(self.now(), &changes);
        self.apply_watch_outcome(connection, outcome);
    }

    /// Apply everything the policy holds under `trigger`, if anything.
    ///
    /// A flush is where the session ledger is spent, so it — not only the
    /// enqueue path — is a place the policy can degrade: a client that paces
    /// small windows below the pending cap is refused here when its ledger runs
    /// out. The outcome carries that one transition, so both paths report it
    /// identically.
    fn flush_watcher(&mut self, connection: &Connection, trigger: WatchFlushTrigger) {
        let outcome = self.project.watcher.flush(trigger);
        self.apply_watch_outcome(connection, outcome);
    }

    /// Apply one policy step's outcome: every batch it released, in order, then
    /// the one degradation it caused, if any.
    ///
    /// Both the enqueue and the flush paths end here, so the degradation
    /// transition — mark the project incomplete, publish the new revision, tell
    /// the client once with the recovery named — has exactly one implementation.
    fn apply_watch_outcome(&mut self, connection: &Connection, mut outcome: WatchOutcome) {
        for flush in &mut outcome.flushes {
            self.apply_watch_flush(connection, flush);
        }
        if let Some(degradation) = outcome.degradation {
            // The events the policy will not apply are a hole in the file
            // table, so the project is marked incomplete (which fails every
            // completeness-sensitive answer closed) and the client is told
            // once, with the recovery named.
            self.project.host.mark_watcher_degraded();
            self.publish_input_commit(connection, RefreshSource::WatcherDegradation);
            trace(&self.trace, degradation);
        }
    }

    /// Apply one `workspace/didChangeWatchedFiles` batch (see
    /// `docs/arkts-lsp-design.md` §11.4 文件监视的读取聚合边界).
    ///
    /// The batch is one atomic transaction inside the host
    /// ([`AnalysisHost::apply_watched_changes`]), so a request either observes
    /// the state before the batch or the state after it, and every in-flight
    /// request whose snapshot the batch invalidated is answered
    /// `ContentModified` — which is what `publish_revision` turns on. The
    /// load's self-report (what the batch read, and whether a manifest
    /// rediscovery failed) is dropped here: no protocol request answers with
    /// it, and a later query observes the published snapshot. What the batch
    /// could **not** read is the one part of that report that is not dropped,
    /// because a kept-only-in-memory gap is one the client cannot see:
    /// [`trace_load_gaps`] names the refused paths and the reason.
    fn apply_watch_flush(&mut self, connection: &Connection, flush: &mut WatchFlush) {
        if flush.changes.is_empty() {
            return;
        }
        // The batch is **owned** by this step: the policy released it, so it is
        // out of the pending set and exists nowhere else until the host
        // publishes it. Moving it here (rather than reading it through the
        // outcome) is what lets a step that unwinds between those two points
        // hand it back instead of dropping the client's observations silently —
        // see `requeue_in_flight_watch`.
        self.project.in_flight_watch = Some(std::mem::take(&mut flush.changes));
        #[cfg(test)]
        fault::fire(MessageClass::WatcherBatch, fault::Stage::During);
        if self
            .project
            .in_flight_watch
            .as_ref()
            .is_some_and(|changes| {
                changes
                    .iter()
                    .any(|change| change.path.starts_with(&self.project.config.sdk_root))
            })
        {
            if let Err(error) = self.project.host.preflight_watched_batch() {
                self.trace.emit_user_error(format!(
                    "the watched SDK generation was not loaded because {error}; its events were \
                     requeued and the previous generation remains active"
                ));
                self.requeue_in_flight_watch();
                return;
            }
            let sdk = self.project.shared_sdk.load(
                self.loader_io.as_ref(),
                &self.project.config.sdk_root,
                sdk_isolation(&self.project.scope, &self.project.config.sdk_root).as_deref(),
            );
            if sdk != self.project.host.snapshot().sdk {
                if let Err(error) = self.project.host.set_sdk(sdk) {
                    self.trace.emit_user_error(format!(
                        "the watched SDK generation was not published; its events were requeued \
                         and the previous generation remains active: {error}"
                    ));
                    self.requeue_in_flight_watch();
                    return;
                }
                self.project.host.begin_project_build();
            }
        }
        let report = self
            .project
            .host
            .apply_watched_changes(self.project.in_flight_watch.as_deref().unwrap_or_default());
        trace_load_gaps(
            &self.trace,
            "the watched-file batch",
            self.discovery.scope.root(),
            &report.load,
        );
        if report.retirement_refused {
            self.trace.emit_user_error(
                "the watched-file batch was not published because retired-generation admission \
                 is saturated; its events were requeued and the previous generation remains active"
                    .to_string(),
            );
            self.requeue_in_flight_watch();
            return;
        }
        for change in self.project.in_flight_watch.as_deref().unwrap_or_default() {
            if change.kind == crate::analysis::host::WatchedChangeKind::Deleted {
                self.project.private_inputs.remove(&change.path);
            }
        }
        self.project.in_flight_watch = None;
        self.publish_input_commit(connection, RefreshSource::WatcherBatch);
    }

    /// Return the watcher batch this state owner's current step owned, if it
    /// did not publish it.
    ///
    /// The state owner's boundary calls this when it **contained** a panic: the
    /// host is provably consistent again, so the session is serving on, and the
    /// only honest thing left is to put the client's events back where the
    /// policy holds them. A boundary that ends the session never calls it —
    /// there is no later step to apply them, and the host is dropped with the
    /// loop, so nothing observable depended on the events.
    ///
    /// Returns how many distinct paths went back, so the caller can say so in
    /// the trace it already has to send (a requeue that the policy's own cap
    /// refuses counts the paths it could not hold; see
    /// [`WatchBatcher::requeue`]).
    fn requeue_in_flight_watch(&mut self) -> Option<(usize, usize)> {
        let changes = self.project.in_flight_watch.take()?;
        let returned = self.project.watcher.requeue(self.now(), &changes);
        Some((returned, changes.len()))
    }

    /// Whether `uri`'s open overlay is known not to be the client's text (see
    /// the notification policy above).
    fn is_desynchronised(&self, uri: &str) -> bool {
        self.project.desynchronised.contains(uri)
    }

    /// Record that the server's text for `uri` is not the client's, and tell
    /// the client why its change was refused and what restores it.
    ///
    /// The overlay is deliberately *kept*: it holds the last text the server
    /// could vouch for, which is the closest thing it has to the client's
    /// buffer — for the common case of a change computed against a newer
    /// version it is literally ahead of the notification — and dropping it
    /// would fall every answer for an open file back to the text on disk, which
    /// may be hours older. What the mark adds is the refusal: an incremental
    /// change is a delta against the client's text, and applying deltas to a
    /// text known to be different invents a document neither side sent.
    ///
    /// Only reachable from a failed [`AnalysisHost::change`], which answers
    /// [`EditError::NotOpen`] when the URI has no overlay — so a document *is*
    /// open here, and [`recovery_advice`] is asked with that as fact. (The
    /// refusals that can fire with nothing open are the gates, which ask the
    /// host themselves.)
    fn desynchronise(&mut self, uri: &str, version: i32, error: &EditError) {
        self.project.desynchronised.insert(uri.to_string());
        self.trace.emit_user_error(format!(
            "refused textDocument/didChange for {uri} at version {version}: {error}, so the \
             document is desynchronised — the server's text is not the client's and none of \
             the batch was applied; incremental changes for it are refused until {}",
            recovery_advice(true)
        ));
    }

    /// Record that `uri`'s client text is past the per-file input limit
    /// ([`MAX_INPUT_FILE_BYTES`]), and tell the client.
    ///
    /// This is the same desynchronisation as [`desynchronise`](Self::desynchronise)
    /// for a different reason, and it is a desynchronisation rather than a
    /// plain drop because the two sides then hold different texts: the server
    /// keeps whatever it had (or nothing, for a refused `didOpen`), while the
    /// client has a buffer the server will never hold. A later incremental
    /// change is a delta against *that* buffer, so applying it to the text the
    /// server kept would invent a document neither side sent — the mark makes
    /// the refusal explicit instead (the recovery is the caller's
    /// [`recovery_advice`] string for the state the refused notification left,
    /// and a `didClose` ends the disagreement).
    ///
    /// The mark and the user-facing notice are all this does; the message is
    /// the caller's ([`oversized_text_refusal`]), because what the refused
    /// notification did to the server's state differs between the two arms — a
    /// refused `didChange` leaves the document open on the text the server
    /// could vouch for, while a refused `didOpen` opened nothing at all. The
    /// notice bypasses the trace policy: it is necessary user feedback, not
    /// trace.
    fn refuse_oversized_text(&mut self, uri: &str, message: String) {
        self.project.desynchronised.insert(uri.to_string());
        self.trace.emit_user_error(message);
    }

    /// The client sent the whole document again (or closed it), so the server's
    /// text for `uri` is the client's again — or there is no text left to
    /// disagree about. Clears the mark, and says so when there was one, so the
    /// recovery sits in the log beside the warning that opened it.
    ///
    /// `cause` is what re-established the agreement, for that log line: the two
    /// messages that can are a `didOpen` and a change whose batch carries a
    /// full replacement, and a `didClose` ends the disagreement instead of
    /// resolving it.
    fn synchronised(&mut self, uri: &str, cause: &str) {
        if self.project.desynchronised.remove(uri) {
            trace(&self.trace, format!("{uri} is synchronised again: {cause}"));
        }
    }
}

/// The explicit-reload answer: what the reload enumerated, read and
/// published.
#[derive(Debug, serde::Serialize)]
struct ReloadReport {
    /// The state revision the reload published.
    revision: u64,
    /// Check targets the reload enumerated.
    targets: usize,
    /// Targets the published inputs answer.
    loaded: usize,
    /// Inputs the reload gathered (files + directory listings).
    files: usize,
    dirs: usize,
    /// Reads that reached the provider during the reload.
    provider_reads: usize,
    truncated: bool,
    failures: usize,
    /// [`InputCompleteness::is_complete`] after the reload: whether the file
    /// table is the project's check targets.
    complete: bool,
    /// [`InputCompleteness::sdk_ambient_complete`] after the reload: whether the
    /// SDK's ambient declaration surface was published completely.
    ///
    /// The second completeness axis on purpose: `complete` says nothing about
    /// whether an unresolved ambient name is absent or merely unknown.
    sdk_ambient_complete: bool,
    /// [`InputCompleteness::watcher_degraded`] after the reload. A successful
    /// reload always reports `false` (it is the recovery entry point); the
    /// field is carried so a reader can see the recovery rather than infer it
    /// from `complete`.
    watcher_degraded: bool,
}

impl ReloadReport {
    fn new(revision: u64, load: &ProjectLoad, completeness: InputCompleteness) -> ReloadReport {
        let report = &load.report;
        ReloadReport {
            revision,
            targets: completeness.targets,
            loaded: completeness.loaded,
            files: report.files,
            dirs: report.dirs,
            provider_reads: report.provider_reads(),
            truncated: completeness.truncated,
            failures: completeness.failures,
            complete: completeness.is_complete(),
            sdk_ambient_complete: completeness.sdk_ambient_complete(),
            watcher_degraded: completeness.watcher_degraded,
        }
    }
}

/// Answer `arkts/reloadProject`: a discovery failure is an error response, not
/// a server shutdown.
///
/// The reload runs **entirely on the state owner** — it re-discovers the project
/// and republishes every input in one transaction — so it goes through
/// [`contained_handoff`] exactly like the poolable capabilities' state-thread
/// half. A panic here is answered like any other handler's, and the session's
/// own boundary ([`state_owner_step`]) then decides whether the host it was
/// mutating is still consistent enough to serve on.
fn reload_project(
    connection: &Connection,
    state: &mut ServerState,
    claim: &mut AnswerClaim,
    uri: Option<&str>,
) -> anyhow::Result<()> {
    let id = claim.id().clone();
    let target = match state.reload_target_root(uri) {
        Ok(target) => target,
        Err(message) => {
            return answer_for_session(connection, claim, |id| {
                error_response(id.clone(), ErrorCode::InvalidParams, message)
            });
        }
    };
    #[cfg(test)]
    fault::fire(MessageClass::Reload, fault::Stage::During);
    // A paused root is resumed by the same owner hint: the command that makes a
    // project current must not have a second, pause-leaving path.
    if state.is_paused(&target) {
        match state.resume_project_root(connection, &target) {
            Ok(true) => {
                claim.claim();
                state.project.pending_reload = Some(id.clone());
                state.project.reload_build_in_flight = true;
                if state.project.host.build_in_flight() {
                    state.advance_project_build(connection);
                }
                if state
                    .project
                    .pending_reload
                    .as_ref()
                    .is_some_and(|pending| *pending == id)
                {
                    state.note_reload_pending();
                }
                return Ok(());
            }
            Ok(false) => {}
            Err(message) => {
                return answer_for_session(connection, claim, |id| {
                    error_response(id.clone(), ErrorCode::InternalError, message)
                });
            }
        }
    }
    if !state.activate_project(&target) {
        return answer_for_session(connection, claim, |id| {
            error_response(
                id.clone(),
                ErrorCode::InvalidParams,
                format!("no loaded project is anchored at {}", target.display()),
            )
        });
    }
    // The reload starts a **stepped** load on the state owner, so it takes the
    // answer over only once the request is the build's to answer: a panic
    // before this point is the session's to answer, and the boundary asks the
    // host whether the state it was mutating is consistent enough to serve on.
    state.observe_reload(connection);
    match state.reload_project(connection) {
        // The discovery succeeded and the load is now **in flight**. The
        // response is owed, but not yet: it is sent from the build's terminal
        // step, where the finished report exists
        // (`ServerState::finish_reload_build`). Answering here would mean
        // either draining the load — which is what this change removes — or
        // sending a report about a load that has not run. The claim is taken
        // over before the id is handed on, so the boundary never answers a
        // request the build owns; the entry the claim guards is closed by its
        // own `Drop`, exactly once, when this step ends.
        Ok(()) => {
            claim.claim();
            state.project.pending_reload = Some(id);
            Ok(())
        }
        // Discovery failed before any load started, so there is nothing in
        // flight and nothing owed later: this is an error response, not a
        // server shutdown, and it is the session that sends it.
        Err(error) => answer_for_session(connection, claim, |id| {
            error_response(
                id.clone(),
                ErrorCode::InternalError,
                format!("project reload failed: {error}"),
            )
        }),
    }
}

/// `workspace/executeCommand`: the standard carrier of the explicit reload and
/// explicit unload.
///
/// The handler is deliberately thin: it parses the command's declared arguments,
/// validates the command id and the optional owning URI, then reuses
/// [`begin_reload`] or [`ServerState::unload_project`]. Neither algorithm lives
/// here; the workspace host owns both.
struct ProjectCommand;

impl RequestHandler for ProjectCommand {
    fn method(&self) -> &'static str {
        commands::EXECUTE_COMMAND_METHOD
    }

    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool> {
        let params =
            match extract_params::<lsp_types::ExecuteCommandParams>(self.method(), &request) {
                Ok(params) => params,
                Err(response) => {
                    ctx.answer_for_session(|_| response)?;
                    return Ok(false);
                }
            };
        match params.command.as_str() {
            commands::RELOAD_PROJECT => {
                let arguments = match commands::parse_reload_project_arguments(&params.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        ctx.answer_for_session(|id| {
                            error_response(
                                id.clone(),
                                ErrorCode::InvalidParams,
                                error.message().to_string(),
                            )
                        })?;
                        return Ok(false);
                    }
                };
                let connection = ctx.connection;
                let state = &mut *ctx.state;
                let claim = registered_claim(ctx.claim);
                begin_reload(connection, state, claim, arguments.uri.as_deref())?;
                Ok(false)
            }
            commands::UNLOAD_PROJECT => {
                let arguments = match commands::parse_unload_project_arguments(&params.arguments) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        ctx.answer_for_session(|id| {
                            error_response(
                                id.clone(),
                                ErrorCode::InvalidParams,
                                error.message().to_string(),
                            )
                        })?;
                        return Ok(false);
                    }
                };
                let outcome = ctx
                    .state
                    .unload_project(ctx.connection, arguments.uri.as_deref());
                match outcome {
                    Ok(report) => {
                        let value = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
                        ctx.answer_for_session(|id| Response::new_ok(id.clone(), value))?;
                    }
                    Err(message) => {
                        ctx.answer_for_session(|id| {
                            error_response(id.clone(), ErrorCode::InvalidParams, message)
                        })?;
                    }
                }
                Ok(false)
            }
            command => {
                ctx.answer_for_session(|id| {
                    error_response(
                        id.clone(),
                        ErrorCode::InvalidParams,
                        format!(
                            "unknown command `{command}`; advertised commands are {}",
                            commands::COMMANDS.join(", ")
                        ),
                    )
                })?;
                Ok(false)
            }
        }
    }
}

/// Whether `uri` names a file in `root`, accepting the canonical spelling of a
/// symlinked workspace.
///
/// The broker routes by canonical longest prefix, so the backend must not
/// reject the same URI merely because the client spelled an existing path
/// through a symlink. `..` components are resolved before that comparison: a
/// URI must not escape the project by spelling `root/../elsewhere`, which the
/// broker's normalized resolver would route elsewhere (or nowhere) and this
/// server would otherwise accept. A path that does not exist yet is resolved
/// through its closest existing ancestor; a non-`file:` or undecodable URI
/// names no project.
///
/// The broker keeps the same resolver in `hapx::lsp::uri`; the dependency
/// direction (`hapx` depends on this crate) forbids sharing the function, so
/// both spellings of the rule are kept identical rather than drifting.
pub(super) fn uri_is_within_project(uri: &str, root: &Path) -> bool {
    let Some(path) = crate::text::uri_to_path(uri) else {
        return false;
    };
    let normalized = normalize_lexically(&path);
    if normalized.starts_with(normalize_lexically(root)) {
        return true;
    }
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let canonical_path = path
        .canonicalize()
        .ok()
        .or_else(|| canonicalize_with_missing_tail(&path))
        .unwrap_or(normalized);
    canonical_path.starts_with(canonical_root)
}

/// Resolve `.` and `..` without touching the filesystem.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Resolve the longest existing prefix and append the missing tail.
///
/// Editors can name a file that does not exist yet, and macOS spells a
/// symlinked workspace differently from its canonical root; resolving through
/// the closest existing ancestor covers both.
fn canonicalize_with_missing_tail(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(mut canonical) = current.canonicalize() {
            for component in tail.iter().rev() {
                canonical.push(component);
            }
            return Some(canonical);
        }
        tail.push(current.file_name()?.to_os_string());
        current = current.parent()?;
    }
}

/// Start one explicit reload and advance the build it started.
///
/// Both entry points — the deprecated `arkts/reloadProject` request and
/// `workspace/executeCommand` with `arkts.reloadProject` — call this, so their
/// report, watcher recovery, cancellation and shutdown behavior are the same
/// code path rather than two paths kept in sync by hand.
///
/// The reload **starts** a build rather than waiting for one, so the build is
/// advanced once here. Without this the reload would wait for a build nothing
/// was driving: a deadlock that only appears once the reload is stepped rather
/// than drained. This is the same bounded work the next message would do, and
/// the loop's own build tick carries the build on with no further traffic at
/// all — so a client that sends nothing else still gets its reload answered; a
/// project larger than the bound needs further steps, from the tick or from
/// messages.
///
/// A build too large for one bound leaves the reload unanswered on purpose: it
/// is answered by the terminal step a tick or a later message reaches. Say so,
/// rather than letting the client read silence as a hang.
fn begin_reload(
    connection: &Connection,
    state: &mut ServerState,
    claim: &mut AnswerClaim,
    uri: Option<&str>,
) -> anyhow::Result<()> {
    let id = claim.id().clone();
    reload_project(connection, state, claim, uri)?;
    if state.project.host.build_in_flight() {
        state.advance_project_build(connection);
    }
    if state
        .project
        .pending_reload
        .as_ref()
        .is_some_and(|pending| *pending == id)
    {
        state.note_reload_pending();
    }
    Ok(())
}

/// The one line a session writes about its request pool when it ends
///
/// It reports the **documented defaults** (worker count, the two queue
/// budgets, the fairness quota) beside the observed shape (the two queue
/// high-water marks and how many queued requests the budget evicted), so the
/// numbers a baseline compares are the ones the session actually ran with.
/// Nothing here decides anything: the pool's budgets are set at construction,
/// and this is the report.
fn report_pool_budget(policy: &TracePolicy, pool: &TaskPool) {
    trace(
        policy,
        format!(
            "request pool: workers={} interactive_capacity={} background_capacity={}              background_quota={} interactive_peak={} background_peak={} evictions={} cancelled_before_start={} queued={}",
            pool.workers(),
            pool.interactive_capacity(),
            pool.background_capacity(),
            pool.background_quota(),
            pool.interactive_peak(),
            pool.background_peak(),
            pool.evictions(),
            pool.cancelled_before_start(),
            pool.queued(),
        ),
    );
}

/// What the session tells a request whose background build failed.
///
/// The wording names the failure and the recovery, because the refusal is the
/// client's only signal that the capability is still serviceable: the build is
/// gone, the generation the session serves is untouched, and the next request
/// starts a new build.
///
/// This is an error **response**; the client trace uses
/// [`preparation_failure_trace`], which never copies the panic payload.
fn preparation_failure_reason(failure: &BuildFailure) -> String {
    match failure {
        BuildFailure::AdmissionRefused { error } => format!(
            "the background build this request waited for was not published because {error}; \
             automatic retry for this generation is disabled, so the request must be retried \
             after project inputs change or an explicit reload"
        ),
        BuildFailure::Panicked { message } => format!(
            "the background build this request waited for failed: its worker panicked ({message}); \
             the server keeps serving the generation it last published and the request can be \
             retried"
        ),
        BuildFailure::Vanished => {
            "the background build this request waited for failed: its worker \
                                   ended without reporting an outcome; the server keeps serving \
                                   the generation it last published and the request can be retried"
                .to_string()
        }
    }
}

/// The client trace for a failed background build.
///
/// A panic payload can contain client-derived text, server source locations or
/// absolute paths the client never sent. The error response may keep the
/// payload for the request's diagnosis; the **trace** must not, so the
/// `Panicked` arm states the category and points at stderr (where the panic
/// hook already wrote the detail) instead of copying it.
fn preparation_failure_trace(failure: &BuildFailure) -> String {
    match failure {
        BuildFailure::AdmissionRefused { error } => format!(
            "the background build was refused by retired-generation admission ({error}); no \
             provider result was published and this generation will not start that build again"
        ),
        BuildFailure::Panicked { .. } => {
            "the background build this request waited for failed: its \
             worker panicked; the panic detail was written to the server's stderr and is not \
             copied into this trace; the server keeps serving the generation it last published \
             and the request can be retried"
                .to_string()
        }
        BuildFailure::Vanished => preparation_failure_reason(failure),
    }
}

/// The one line a background preparation writes when it publishes: what the
/// load read through the provider, and how many of its changes the state owner
/// had already moved past.
fn preparation_trace(dropped: usize, report: &LoadReport) -> String {
    format!(
        "background preparation published: files={} dirs={} provider_files={} provider_dirs={} \
         provider_dir_pages={} stale_changes_dropped={dropped}",
        report.files,
        report.dirs,
        report.provider_files,
        report.provider_dirs,
        report.provider_dir_pages,
    )
}

/// How many workers the session's pool is built with: one per available
/// parallelism, with a small floor for a platform that cannot report it.
fn pool_workers() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
}

/// The tick the message loop's next receive may wait until, if any deadline
/// is armed.
///
/// The **earliest** wins. A build tick must never wait behind a watcher
/// debounce that is further out — that is the stall fixes — a
/// watcher flush must never be postponed by a build's tick, and an
/// unanswered refresh request's response budget must never be
/// held behind either, because the loop owns that release exactly like it
/// owns the other two. `None` means nothing is armed, which is the only
/// state in which the loop may block on `receiver.recv()`: a build in flight
/// always has a tick, so a build can never be parked behind an unbounded
/// wait.
///
/// An absolute-tick comparison, so it is pure and testable without a running
/// loop; the caller decides the deadlines from the host, the policy and the
/// refresh scheduler.
fn receive_deadline(
    watcher: Option<WatchTick>,
    build: Option<WatchTick>,
    refresh: Option<WatchTick>,
    metrics: Option<WatchTick>,
    preparation: Option<WatchTick>,
) -> Option<WatchTick> {
    [watcher, build, refresh, metrics, preparation]
        .into_iter()
        .flatten()
        .min()
}

/// The full message loop. Implemented by the server backend; the skeleton
/// holds the shape so protocol tests can be written against
/// [`crate::server::run_connection`].
///
/// `loader` is a [`BackedLoader`](super::BackedLoader), not a bare
/// `Arc<dyn LoaderIo>`: the loop can only be reached through
/// [`install_backing`](super::install_backing), so a new entry point cannot
/// pass a provider that skipped the session's backing policy without a compile
/// error.
pub(super) fn run(
    connection: Connection,
    config: ServerConfig,
    loader: super::BackedLoader,
    policy: WatchPolicy,
    #[cfg(debug_assertions)] stage_tap: Option<crate::trace::Tap>,
) -> anyhow::Result<()> {
    // The wrapper's only job is to prove the policy was installed; from here on
    // the loop reads through the same provider it always did.
    let loader_io = loader.into_loader_io();
    // Initialize handshake. `initialize` is the one request a client is
    // guaranteed to be blocked on, so *every* failure between here and
    // `initialize_finish` answers it first and only then stops the server
    // (`R1-INIT-FAILURE-RESPONSE`). Returning without a response
    // leaves the client waiting on a request that will never be answered, which
    // it can only report as a dead connection.
    let (id, params_value) = connection
        .initialize_start()
        .map_err(|_| anyhow::anyhow!("initialize handshake failed"))?;
    let params = match super::lifecycle::parse_initialize(&params_value) {
        Ok(params) => params,
        Err(error) => {
            return reject_initialize(&connection, id, ErrorCode::InvalidParams, error.message);
        }
    };
    let caps = capabilities::capabilities(&params.capabilities);
    let initialize_result = capabilities::InitializeResultWire {
        capabilities: caps,
        server_info: Some(lsp_types::ServerInfo {
            name: "arkts-lsp".to_string(),
            // Version *plus* the compile-time build id, so two builds of the
            // same crate version are distinguishable in an editor's logs and
            // in the `hapx serve lsp --experimental` startup summary, which
            // prints the same string (`crate::build_version`).
            version: Some(crate::build_version()),
        }),
    };

    // What this session serves, decided before the project is read (issues
    // ): the client's workspace wins over the configured roots, and a
    // workspace with no usable project manifest is served **detached** rather
    // than refused. A resolution that *is* an error — an invalid
    // `--project-path`, or a manifest that exists and cannot be used — answers
    // `initialize` with that error instead of starting a session that would
    // misdescribe what it serves.
    //
    // Discovery policy has its own precedence: an explicit command-line value
    // wins, the client's `initializationOptions.hapx.discovery` fills whatever
    // the command line left unset, and delivery defaults fill the rest. Merging
    // happens here, once, because the client's options only exist from
    // `initialize` on; the resolved policy is then fixed for the process.
    let client_preferences =
        match DiscoveryPreferences::from_initialize_options(params.initialization_options.as_ref())
        {
            Ok(preferences) => preferences,
            Err(error) => {
                // `DiscoveryConfigError` already names the offending path for
                // every key (mode/scanDepth/maxProjects) and for the top-level
                // shapes. Prefixing it again would produce messages like
                // "initializationOptions.hapx.discovery: initializationOptions
                // must be an object", so the boundary only forwards it.
                return reject_initialize(
                    &connection,
                    id,
                    ErrorCode::InvalidParams,
                    error.to_string(),
                );
            }
        };
    let (workspace_roots, workspace_source) =
        resolve_workspace_roots(&params, config.workspace_roots());
    let discovery_policy = config.effective_discovery(&client_preferences);
    let discovery =
        match resolve_workspace_scope(&workspace_roots, workspace_source, &discovery_policy) {
            Ok((_, report)) => report,
            Err(error) => {
                // The client's params are well-formed — it sent a valid workspace
                // folder. What failed is on this side: a configured `--project-path`
                // the command line accepted but the filesystem does not, or a
                // manifest on disk that cannot be read. That is the server's
                // problem to report, not the client's mistake, so it is an internal
                // error, exactly as a project the preload rejects below is.
                return reject_initialize(
                    &connection,
                    id,
                    ErrorCode::InternalError,
                    format!("initialize failed: {error}"),
                );
            }
        };
    if config.verbose() {
        eprintln!("{}", discovery.summary());
        if let Some(degrade) = discovery.degrade_message() {
            eprintln!("{degrade}");
        }
    }

    // The project preload runs before the handshake completes: once the client
    // has `initialize`, the input database already holds the project, so the
    // first request (and the first `didOpen`) never waits for a disk walk. A
    // project the server cannot discover fails here, and the client is told why
    // instead of being left with a language server that silently never becomes
    // ready.
    let mut state = match ServerState::new(
        &config,
        discovery,
        loader_io,
        &connection,
        policy,
        WatcherRegistration::for_client(&params.capabilities),
        &params.capabilities,
    ) {
        Ok(state) => state,
        Err(error) => {
            return reject_initialize(
                &connection,
                id,
                ErrorCode::InternalError,
                format!("initialize failed: {error}"),
            );
        }
    };
    state.discovery_policy = discovery_policy;
    // Attach the production meter before the loop serves the first request:
    // every response the session sends is classified once, in release too.
    connection
        .sender
        .attach_outcomes(Arc::clone(&state.outcomes));
    state.load_workspace_projects(&connection, policy);
    // the session's stage tap (only the stdio session that started
    // a trace recorder has one) joins the state before the first message is
    // handled, so every request from `initialized` on carries stage records.
    #[cfg(debug_assertions)]
    {
        state.stage_tap = stage_tap;
        #[cfg(debug_assertions)]
        if let Some(tap) = &state.stage_tap {
            state.project.host.set_retire_tap(tap.clone());
            for project in &mut state.parked_projects {
                project.host.set_retire_tap(tap.clone());
            }
        }
    }
    // Serialising the `initialize` result is the one step between here and the
    // client being answered: a `?` on it would stop the server with the client
    // still blocked on `initialize` (W22). The result is a fixed struct, so the
    // failure is unreachable today; the answer-first shape is the contract
    // (`R1-INIT-FAILURE-RESPONSE`).
    let initialize_value = match serde_json::to_value(initialize_result) {
        Ok(value) => value,
        Err(error) => {
            return reject_initialize(
                &connection,
                id,
                ErrorCode::InternalError,
                format!("initialize failed: the result could not be serialised: {error}"),
            );
        }
    };
    connection.initialize_finish(id, initialize_value)?;
    // a session that could not attach a project says so once, after
    // the handshake, so the client is not left guessing why some answers are
    // bounded. It is sent after `initialize` because a client only starts
    // reading the stream once the handshake answers. An attached session sends
    // nothing; the whole resolution report is the `--verbose` line printed
    // above, so the two cannot disagree about what ran.
    report_discovery(&state.trace, &state.discovery);
    // an attached session whose SDK model indexed
    // no package is degraded in a way the discovery report cannot express, so it
    // says so once, in the same window the detached notice uses. A detached
    // session is already covered by `report_discovery` above.
    if state.project.scope.is_attached() {
        report_missing_sdk(
            &state.trace,
            state.project.host.snapshot().sdk.is_available(),
        );
    }
    // The client has acknowledged `initialize`, so the session is live and the
    // client is listening: ask it to watch the files this server observes
    // — but only when it advertised dynamic registration
    // (catalog::WATCHED_FILES_GATE). The request is fire-and-forget in the sense
    // that the loop never blocks on its answer; the answer is folded in by
    // `handle_message` below, and a refusal only degrades to "no watcher" with
    // one bounded trace. A closed channel means the client is already gone; the
    // loop is about to observe the same thing, and the registration is not worth
    // failing the session for.
    if let Some(request) = state.watcher_registration.request() {
        let _ = connection.sender.send(Message::Request(request));
    }
    let cancels = Cancellation::new();
    let pool = Arc::new(TaskPool::new(pool_workers()));
    // the session's background preparation shares this pool.
    // Installed before the first message so the first project publication can
    // start its catalog build.
    state.pool = Some(Arc::clone(&pool));
    let _request_shutdown = cancels.shutdown_guard();
    let hover_markup = capabilities::negotiate_hover_markup(&params.capabilities);
    let mut warmup_shutdown: Vec<_> = std::iter::once(&state.project)
        .chain(state.parked_projects.iter())
        .map(|project| {
            (
                project.current_revision.clone(),
                project.sdk_warmup.shutdown_guard(),
            )
        })
        .collect();

    let mut shutting_down = false;
    let mut exit_code = Ok(());
    // The session's own record of how it is surviving state-owner panics. It
    // lives here rather than in a handler because the decision it feeds is the
    // loop's: whether to take the next message at all.
    let mut recovery = StateRecovery::default();
    loop {
        // No request is in flight between messages: the claim is rebuilt for the
        // message below, and dropping it here would only close an entry nobody
        // can cancel any more.
        let mut claim: Option<AnswerClaim> = None;
        for slot in 0..=state.parked_projects.len() {
            if slot > 0 {
                std::mem::swap(&mut state.project, &mut state.parked_projects[slot - 1]);
            }
            let handlers = state.project.handlers(
                hover_markup.clone(),
                state.trace.clone(),
                capabilities::supports_workspace_symbol_location_resolve(&params.capabilities),
            );
            // The watcher policy's deadline is one of the two waits this loop owns,
            // so it is decided before every receive: a deadline that came due while
            // the previous message was handled flushes now.
            if state.watcher_due() {
                state_owner_step(
                    &connection,
                    &mut state,
                    &mut recovery,
                    MessageClass::WatcherBatch,
                    StepKind::Bookkeeping,
                    &mut claim,
                    |state, _claim| {
                        state.flush_watcher(&connection, WatchFlushTrigger::Deadline);
                        Ok(())
                    },
                )?;
            }
            // a refresh request whose response budget has expired is
            // released here, beside the loop's other self-owned waits. The slot is
            // recorded as unanswered and freed so later commits ask again; a client
            // that stops answering refreshes costs one trace and the slot, never
            // the service. The step touches no host state — the scheduler is pure
            // over the tick the loop already reads — so it needs no containment
            // boundary of its own; it lives and dies with the state owner's
            // single-threaded bookkeeping like `build_deadline` does.
            if state.refresh_due() {
                state.take_refresh_timeout(&connection);
            }
            // the memory-statistics sampler is the loop's fourth
            // self-owned wait. Nothing is collected unless the session asked for a
            // level, and when it did not this branch and the deadline below are
            // inert — `metrics_due` is false and `metrics_deadline` is `None`, so
            // the loop's receive is exactly the one it would have without this
            // module.
            if state.metrics_due() {
                state.emit_metrics(&pool);
            }
            // The project build's tick is the other, and it is decided **here**, at
            // the top of every iteration, so that the one branch below which never
            // reaches `handle_message` — `workspace/didChangeWatchedFiles` only
            // enqueues and `continue`s — cannot park the loop with a build in
            // flight and never advance it. One tick advances the build
            // by exactly one bounded batch, and the `continue` re-checks inbound
            // messages before the next wait, so a build can never monopolise the
            // state owner.
            // a background preparation is published here, beside the
            // loop's other self-owned steps, and the requests parked on it are
            // re-dispatched. Publishing is a host mutation, so the step goes through
            // the same boundary as every other one. A finished build is settled
            // without waiting for the poll tick; one that is still reading is waited
            // for through `preparation_deadline`.
            if state.sdk_warmup_pending() {
                state_owner_step(
                    &connection,
                    &mut state,
                    &mut recovery,
                    MessageClass::ProjectBuild,
                    StepKind::Bookkeeping,
                    &mut claim,
                    |state, _claim| {
                        state.start_sdk_warmup(&pool);
                        Ok(())
                    },
                )?;
            }
            let preparation = state.preparation_deadline();
            if state.preparation_ready()
                || preparation.is_some_and(|deadline| state.now() >= deadline)
            {
                state_owner_step(
                    &connection,
                    &mut state,
                    &mut recovery,
                    MessageClass::ProjectBuild,
                    StepKind::Bookkeeping,
                    &mut claim,
                    |state, _claim| {
                        state.settle_preparation(&connection, &cancels, &pool, &handlers)
                    },
                )?;
            }
            // the background catalog preparation is one of the
            // loop's self-owned speculative steps. It is decided after any
            // preparation settled, because a publication inside that step is
            // what requests it, and before the receive, so a request queued
            // behind a publication observes the flight the publication started
            // instead of racing it.
            if state.project.symbol_catalog_prewarm_pending() {
                state_owner_step(
                    &connection,
                    &mut state,
                    &mut recovery,
                    MessageClass::ProjectBuild,
                    StepKind::Bookkeeping,
                    &mut claim,
                    |state, _claim| {
                        if let Some(pool) = state.pool.clone() {
                            state.project.start_symbol_catalog_prewarm(&pool);
                        }
                        Ok(())
                    },
                )?;
            }
            let build = state.build_deadline();
            if build.is_some_and(|deadline| state.now() >= deadline) {
                // The tick is the loop's own step rather than a client message, but
                // it mutates the host (its terminal batch publishes the whole new
                // generation), so it goes through the same one boundary — and its
                // class is armable like every other, so "which step failed" stays a
                // fact the seam can name.
                state_owner_step(
                    &connection,
                    &mut state,
                    &mut recovery,
                    MessageClass::ProjectBuild,
                    StepKind::Bookkeeping,
                    &mut claim,
                    |state, _claim| {
                        #[cfg(test)]
                        fault::fire(MessageClass::ProjectBuild, fault::Stage::During);
                        state.advance_project_build_tick(&connection);
                        Ok(())
                    },
                )?;
            }
        }
        if std::iter::once(&state.project)
            .chain(&state.parked_projects)
            .any(|project| {
                project.preparation.release
                    || project
                        .preparation
                        .running
                        .as_ref()
                        .is_some_and(BackgroundBuild::is_settled)
            })
        {
            continue;
        }
        let (watcher, build, preparation) = state.project_deadlines();
        // The wait is the earliest of the watcher deadline, the build tick and
        // the refresh response budget. A build in flight arms its
        // tick unconditionally, so the unbounded `recv` below is reachable only
        // when none of the three waits exists.
        let mut message = match receive_deadline(
            watcher,
            build,
            state.refresh_deadline(),
            state.metrics_deadline(),
            preparation,
        ) {
            Some(deadline) => {
                let wait = deadline.saturating_sub(state.now());
                match connection
                    .receiver
                    .recv_timeout(Duration::from_millis(wait))
                {
                    Ok(message) => message,
                    // One of the two deadlines came due with nothing else to
                    // handle; the top of the loop decides which one (and rearms
                    // it), so this arm flushes nothing twice.
                    Err(RecvTimeoutError::Timeout) => continue,
                    // The client's end is gone: this is where the blocking
                    // `for message in &connection.receiver` iteration ended too.
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match connection.receiver.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };
        let class = message_class(&message);
        if let Message::Request(request) = &message
            && request.method != "shutdown"
            && !shutting_down
        {
            claim = Some(AnswerClaim::new(&cancels, &request.id));
        }
        let mut consumed = false;
        state_owner_step(
            &connection,
            &mut state,
            &mut recovery,
            class,
            StepKind::Bookkeeping,
            &mut claim,
            |state, _claim| {
                consumed = state.workspace_event(&connection, &message);
                if !consumed {
                    state.route_message(&connection, &message);
                }
                Ok(())
            },
        )?;
        if consumed {
            continue;
        }
        let projection_roots: Vec<_> = std::iter::once(&state.project)
            .chain(&state.parked_projects)
            .filter(|project| project.scope.is_attached())
            .map(|project| {
                (
                    project.scope.root().to_path_buf(),
                    project.physical_root.clone(),
                )
            })
            .collect();
        if let Err(reason) = connection.sender.normalize(&mut message, &projection_roots) {
            if matches!(message, Message::Request(_)) {
                let response =
                    registered_claim(&mut claim).answer_refused(ErrorCode::ServerCancelled, reason);
                let _ = connection.sender.send(Message::Response(response));
            } else {
                trace(&state.trace, reason.to_owned());
            }
            continue;
        }
        for project in std::iter::once(&state.project).chain(&state.parked_projects) {
            if !warmup_shutdown
                .iter()
                .any(|(revision, _)| Arc::ptr_eq(revision, &project.current_revision))
            {
                warmup_shutdown.push((
                    project.current_revision.clone(),
                    project.sdk_warmup.shutdown_guard(),
                ));
            }
        }
        let handlers = state.project.handlers(
            hover_markup.clone(),
            state.trace.clone(),
            capabilities::supports_workspace_symbol_location_resolve(&params.capabilities),
        );
        if let Some(request) = is_shutdown(&message) {
            let id = request.id.clone();
            // Shutdown is one of the explicit flush rules: events the client
            // reported before asking to stop are observations, so they are
            // applied (and their gaps traced) before the session ends.
            state_owner_step(
                &connection,
                &mut state,
                &mut recovery,
                class,
                StepKind::Bookkeeping,
                &mut claim,
                |state, _claim| {
                    // the refresh sender closes **before** the
                    // shutdown flush — the events the client reported before
                    // asking to stop are still applied (the commit is real),
                    // but a session that is ending asks for no refresh, and a
                    // request still in flight is dropped rather than left
                    // unanswered behind the exit. The next session's preload
                    // is the recovery.
                    state.diagnostic_refresh.begin_shutdown();
                    cancels.cancel_all();
                    state.shutdown_projects(&connection);
                    Ok(())
                },
            )?;
            // An unanswered registration is not left pending past the stop:
            // there is no watcher to track, and the session retains nothing.
            state.watcher_registration.abandon();
            connection.sender.send(Message::Response(Response::new_ok(
                id,
                serde_json::Value::Null,
            )))?;
            shutting_down = true;
            continue;
        }
        if is_exit(&message) {
            // The client may send `exit` without a fresh `shutdown`; the flush
            // rule is the same either way.
            state_owner_step(
                &connection,
                &mut state,
                &mut recovery,
                class,
                StepKind::Bookkeeping,
                &mut claim,
                |state, _claim| {
                    // the refresh sender closes **before** the
                    // shutdown flush — the events the client reported before
                    // asking to stop are still applied (the commit is real),
                    // but a session that is ending asks for no refresh, and a
                    // request still in flight is dropped rather than left
                    // unanswered behind the exit. The next session's preload
                    // is the recovery.
                    state.diagnostic_refresh.begin_shutdown();
                    cancels.cancel_all();
                    state.shutdown_projects(&connection);
                    Ok(())
                },
            )?;
            state.watcher_registration.abandon();
            exit_code = if shutting_down {
                Ok(())
            } else {
                Err(anyhow::anyhow!("exit without shutdown"))
            };
            break;
        }
        if shutting_down {
            if let Message::Request(request) = message {
                connection.sender.send(Message::Response(error_response(
                    request.id,
                    ErrorCode::InvalidRequest,
                    "server is shutting down",
                )))?;
            }
            continue;
        }
        // A watcher notification is only *enqueued* here. The policy decides
        // when it becomes an observation: the deadline, the hard cap, the
        // barrier below, a reload or shutdown. This is what bounds a storm's
        // pending state and its flush count instead of buying one budget per
        // notification.
        //
        // This branch `continue`s before `handle_message`, so it never advances
        // an in-flight build itself. It does not have to: the loop decides the
        // build tick at the top of every iteration, before this branch, so a
        // client whose only traffic is watcher events still sees its build
        // settle.
        //
        // The whole step is contained like any other state-owner step: the
        // enqueue and the flushes it releases both touch the host here, so the
        // containment the document notifications get covers them too.
        if let Message::Notification(notification) = &message
            && is_watched_files_notification(&message)
        {
            state_owner_step(
                &connection,
                &mut state,
                &mut recovery,
                class,
                StepKind::Bookkeeping,
                &mut claim,
                |state, _claim| {
                    state
                        .for_each_project(|state| state.enqueue_watched(&connection, notification));
                    Ok(())
                },
            )?;
            continue;
        }
        // Barrier: any other message is handled only after the events queued
        // before it, so a request observes every observation the client made
        // ahead of it. The barrier flush is free (it never spends the cap-sized
        // flush budget).
        state_owner_step(
            &connection,
            &mut state,
            &mut recovery,
            class,
            StepKind::Bookkeeping,
            &mut claim,
            |state, _claim| {
                state.for_each_project(|state| {
                    state.flush_watcher(&connection, WatchFlushTrigger::Barrier)
                });
                Ok(())
            },
        )?;
        // The one boundary, over the dispatch of the message the loop received:
        // every class above reaches the host through here or through one of the
        // steps the loop runs beside it, and a panic is contained exactly when
        // the host can prove it committed every transaction it started.
        //
        // What a containment does and does not do is stated once, at
        // [`state_owner_step`]. What it deliberately does *not* do is answer a
        // request: the request layers own that (`contained_response`,
        // `contained_handoff`), so a request the pool has already taken can
        // never be answered twice.
        // The claim is registered here, before the message is dispatched, so the
        // session owns the answer from the first byte of a request and the
        // boundary can answer it if the dispatch never gets far enough for a
        // handler to take it over.
        if let Message::Request(request) = &message {
            // one client pull, counted where the loop received it.
            // A pull a preparation parked is re-dispatched by
            // `release_deferred`, which calls `handle_message` directly, so
            // counting here counts each client request exactly once.
            state.note_diagnostic_pull(&request.method);
            if claim.is_none() {
                claim = Some(AnswerClaim::new(&cancels, &request.id));
            }
        }
        let mut exit = false;
        state_owner_step(
            &connection,
            &mut state,
            &mut recovery,
            class,
            StepKind::Message,
            &mut claim,
            |state, claim| {
                // Inside the boundary, not before it, and on the dispatch of
                // this message rather than on the flushes that precede it: an
                // injected failure is a real panic on the state owner, and a
                // "panic before handling" has to be one the dispatch can suffer.
                #[cfg(test)]
                fault::fire(class, fault::Stage::Before);
                exit = handle_message(
                    &connection,
                    state,
                    &cancels,
                    &pool,
                    &handlers,
                    message,
                    claim,
                )?;
                Ok(())
            },
        )?;
        if exit {
            break;
        }
    }
    exit_code
}

// Capability compute functions: pure `(snapshot, params) -> result`. The
// dispatch wrappers in [`Pooled`] and [`Inline`] supply the cancellation,
// staleness, and response handling around them.

/// `workspace/diagnostic`: the project-wide pull report over the
/// project's check targets, bounded, cancellable and streamed.
///
/// # The three stages, in order
///
/// 1. **Prepare** (state owner, [`ServerState::prepare_workspace_diagnostics`]):
///    at most one bounded project load per revision, and none at all when the
///    published table already is the project's check-target set. This is the
///    only stage that may touch the provider.
/// 2. **Plan** (here, over the frozen snapshot): intersect the load's retained
///    check-target enumeration with the snapshot's published inputs, add the
///    open buffers outside it, and order the result by URI. No disk walk.
/// 3. **Compute** (on the request pool): one fixed worker set checks the plan
///    through the shared
///    [`analysis::check::diagnostics`](crate::analysis::check::diagnostics)
///    entry — the same pipeline `hapx check` runs — with a cancellation check
///    before every target and bounded `$/progress` partial results.
///
/// # Honesty
///
/// The report is presented under the one completeness rule the feature layer
/// owns ([`crate::features::WorkspaceCompleteness`]); its summary is sent to
/// the client as a session trace line and as the work-done `End` message, so
/// a partial report says *why* it is partial instead of looking whole. Each
/// per-file result id carries the completeness marker
/// ([`crate::features::diagnostics::workspace_result_id`]), so a stale partial report cannot
/// be answered `Unchanged` once the project becomes whole.
///
/// # The session's check profile
///
/// The executor carries the session's **check profile**: the plan it builds
/// adds the editor's open buffers to whatever project targets the session has,
/// and a detached session has no project targets — so its open buffers are the
/// only targets, and they must be checked at the syntax-only depth rather than
/// reported with the context-missing findings a project-only analysis would
/// emit. The profile is fixed at `initialize` alongside the request table.
enum WorkspaceQuery {
    Diagnostics,
    Symbols(bool),
}

impl RequestHandler for WorkspaceQuery {
    fn method(&self) -> &'static str {
        match self {
            Self::Diagnostics => "workspace/diagnostic",
            Self::Symbols(_) => "workspace/symbol",
        }
    }

    fn handle(&self, ctx: &mut RequestContext<'_>, request: Request) -> anyhow::Result<bool> {
        let params = match self {
            Self::Diagnostics => {
                extract_params::<lsp_types::WorkspaceDiagnosticParams>(self.method(), &request)
                    .map(workspace::WorkspaceParams::Diagnostics)
            }
            Self::Symbols(resolve) => {
                extract_params::<lsp_types::WorkspaceSymbolParams>(self.method(), &request)
                    .map(|params| workspace::WorkspaceParams::Symbols(params, *resolve))
            }
        };
        let params = match params {
            Ok(params) => params,
            Err(response) => {
                ctx.answer_for_session(|_| response)?;
                return Ok(false);
            }
        };
        // `workspace/symbol` is a whole-project answer, and the session's startup
        // preparation (the import surface) publishes a generation of its own.
        // A request that captured a snapshot before that publication would have
        // its own compute superseded, so it waits for the same preparation
        // `textDocument/references` waits for instead of racing it (
        // S8). The start is the same once-per-session preparation the loop's
        // warmup tick would run; deferring lets the loop publish and
        // re-dispatch this request.
        if matches!(params, workspace::WorkspaceParams::Symbols(..)) {
            ctx.state.start_sdk_warmup(ctx.pool);
            if ctx
                .state
                .project
                .preparation
                .running
                .as_ref()
                .is_some_and(|build| build.kind() == BuildKind::StartupImportSurface)
            {
                ctx.defer_request(
                    Message::Request(request),
                    PreparationWait::Inputs(BuildKind::StartupImportSurface),
                );
                return Ok(false);
            }
        }
        // Everything this capability does on the state owner — the prepare step
        // included — belongs to the session's boundary (design §8.4), and the
        // prepare step is the part that mutates the host. A panic before the
        // hand-off below is still the session's answer to give, and the boundary
        // then asks the host whether the state it was mutating is consistent
        // enough to serve on.
        //
        // The one prepare step. It runs on the state owner (here), through the
        // host's own bounded load, and can publish a revision — the compute's
        // snapshot is captured after it, so the staleness guard below compares
        // against the state the snapshot came from.
        for slot in 0..=ctx.state.parked_projects.len() {
            if slot > 0 {
                std::mem::swap(
                    &mut ctx.state.project,
                    &mut ctx.state.parked_projects[slot - 1],
                );
            }
            match ctx.state.prepare_workspace_diagnostics() {
                PreparationOutcome::Ready => {}
                PreparationOutcome::Deferred(kind) => {
                    ctx.defer_request(Message::Request(request), kind);
                    return Ok(false);
                }
                PreparationOutcome::Refused(error) => {
                    ctx.answer_for_session(|id| {
                        error_response(
                            id.clone(),
                            ErrorCode::RequestFailed,
                            format!(
                                "workspace diagnostics were refused before provider work because \
                                 {error}; retry after retired-generation capacity is available"
                            ),
                        )
                    })?;
                    return Ok(false);
                }
            }
        }
        let cancellation = ctx.registered_claim().pending().cancellation_token();
        let mut contexts: Vec<_> = std::iter::once(&ctx.state.project)
            .chain(&ctx.state.parked_projects)
            .filter(|project| {
                project.scope.is_attached() || project.host.snapshot().document_count() > 0
            })
            .map(|project| {
                let snapshot = project.host.snapshot();
                WorkspaceContext {
                    attached: project.scope.is_attached(),
                    snapshot: match cancellation.clone() {
                        Some(token) => snapshot.with_cancellation(token),
                        None => snapshot,
                    },
                    revision: project.current_revision.clone(),
                    targets: project.project_targets.clone().unwrap_or_default(),
                    profile: diagnostic_profile(&project.scope),
                    publication: project.workspace_publication.clone(),
                }
            })
            .collect();
        contexts
            .sort_by(|left, right| left.snapshot.project.root.cmp(&right.snapshot.project.root));
        let cancels = ctx.cancels.clone();
        let sender = ctx.connection.sender.clone();
        let compute_sender = sender.clone();
        let trace_policy = ctx.state.trace.clone();
        // From here a worker owns the answer (see `Pooled`).
        let job_key = ctx.registered_claim().pending().key();
        ctx.registered_claim().claim();
        let answer_id = ctx.registered_claim().pending().schedule();
        ctx.connection
            .sender
            .note_class(&answer_id, JobClass::Background.as_str());
        let job_id = answer_id.clone();
        let refusal_id = answer_id.clone();
        // a whole-project pull is background work with its own
        // eviction answer; see `Pooled::handle`.
        let evicted_id = answer_id.clone();
        let evicted_cancels = ctx.cancels.clone();
        let evicted_sender = ctx.connection.sender.clone();
        let scheduled = ctx.pool.spawn_keyed(
            job_key,
            JobClass::Background,
            move || {
                let response = contained_response(job_id, &cancels, || {
                    workspace::workspace_query_response(
                        &contexts,
                        &cancels,
                        answer_id,
                        &params,
                        &compute_sender,
                        Some(&trace_policy),
                    )
                });
                let _ = sender.send(Message::Response(response));
            },
            move || settle_unqueued(&evicted_cancels, &evicted_sender, evicted_id),
        );
        if let Err(unavailable) = scheduled {
            ctx.cancels.finish(&refusal_id);
            ctx.connection
                .sender
                .send(Message::Response(error_response(
                    refusal_id,
                    ErrorCode::InternalError,
                    format!("request could not be scheduled: {unavailable}"),
                )))?;
        }
        Ok(false)
    }
}

/// `workspace/symbol`: the bounded catalog answer plus the client's optional
/// work-done/partial-result streams.
///
/// The capability has no preparation step: the catalog is the cached projection
/// of the snapshot's declaration index, and the completeness gate runs in the
/// pure feature. The executor exists for the two token streams — a pooled
/// `PooledPrepared` cannot reach the connection's sender — and for the same
/// cancellation/staleness guarantees every pooled request has.
#[cfg(test)]
fn workspace_symbol_response(
    snapshot: &AnalysisSnapshot,
    current_revision: &AtomicU64,
    cancels: &Cancellation,
    id: RequestId,
    params: &lsp_types::WorkspaceSymbolParams,
    resolve_support: bool,
    sender: &Sender,
) -> Response {
    if cancels.is_cancelled(&id) {
        cancels.finish(&id);
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    let progress = WorkspaceSymbolProgress {
        sender: sender.clone(),
        work_done: params.work_done_progress_params.work_done_token.clone(),
        partial: params.partial_result_params.partial_result_token.clone(),
    };
    progress.begin();
    let outcome = crate::features::workspace_symbol::workspace_symbols(
        snapshot,
        &params.query,
        resolve_support,
    );
    if cancels.finish(&id) {
        progress.end("workspace symbols: cancelled".to_string());
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if let Some(reason) = stale_reason(snapshot, current_revision) {
        progress.end("workspace symbols: the project changed".to_string());
        return error_response(
            id,
            ErrorCode::ContentModified,
            format!("document content changed: {reason}"),
        );
    }
    match outcome {
        Ok(symbols) => {
            if progress.partial.is_some() {
                for chunk in symbols.chunks(WORKSPACE_SYMBOL_CHUNK) {
                    progress.chunk(chunk);
                }
                progress.end(format!("workspace symbols: {} result(s)", symbols.len()));
                response_value(id, Option::<lsp_types::WorkspaceSymbolResponse>::None)
            } else {
                progress.end(format!("workspace symbols: {} result(s)", symbols.len()));
                response_value(
                    id,
                    Some(lsp_types::WorkspaceSymbolResponse::Nested(symbols)),
                )
            }
        }
        Err(refusal) => {
            progress.end(format!("workspace symbols refused: {}", refusal.message));
            error_response(id, ErrorCode::RequestFailed, refusal.message)
        }
    }
}

/// The number of symbols one partial-result chunk carries.
const WORKSPACE_SYMBOL_CHUNK: usize = 64;

/// The client's two optional `$/progress` streams for `workspace/symbol`.
struct WorkspaceSymbolProgress {
    sender: Sender,
    work_done: Option<lsp_types::ProgressToken>,
    partial: Option<lsp_types::ProgressToken>,
}

impl WorkspaceSymbolProgress {
    fn send(&self, token: &lsp_types::ProgressToken, value: serde_json::Value) {
        let params = serde_json::json!({ "token": token, "value": value });
        let _ = self
            .sender
            .send(Message::Notification(lsp_server::Notification::new(
                PROGRESS_METHOD.to_string(),
                params,
            )));
    }

    fn begin(&self) {
        if let Some(token) = &self.work_done {
            let value = serde_json::to_value(lsp_types::WorkDoneProgress::Begin(
                lsp_types::WorkDoneProgressBegin {
                    title: "ArkTS workspace symbols".to_string(),
                    cancellable: Some(true),
                    message: Some("searching the declaration catalog".to_string()),
                    percentage: None,
                },
            ))
            .unwrap_or(serde_json::Value::Null);
            self.send(token, value);
        }
    }

    fn end(&self, message: String) {
        if let Some(token) = &self.work_done {
            let value = serde_json::to_value(lsp_types::WorkDoneProgress::End(
                lsp_types::WorkDoneProgressEnd {
                    message: Some(message),
                },
            ))
            .unwrap_or(serde_json::Value::Null);
            self.send(token, value);
        }
    }

    fn chunk(&self, symbols: &[lsp_types::WorkspaceSymbol]) {
        if let Some(token) = &self.partial {
            let value = serde_json::to_value(symbols).unwrap_or(serde_json::Value::Null);
            self.send(token, value);
        }
    }
}

/// Everything one `workspace/diagnostic` answer needs. Grouped so the answer
/// function has one parameter: the pieces are one request's, and threading
/// seven positional arguments invited exactly the mix-up this struct prevents.
struct WorkspaceContext {
    /// Whether this context owns a project; a detached file service has no
    /// declaration catalog of its own and is skipped by `workspace/symbol`.
    attached: bool,
    snapshot: AnalysisSnapshot,
    revision: Arc<AtomicU64>,
    targets: Vec<PathBuf>,
    profile: CheckProfile,
    publication: Arc<Mutex<WorkspacePublication>>,
}

struct WorkspacePull<'a> {
    snapshot: &'a AnalysisSnapshot,
    current_revision: &'a AtomicU64,
    cancels: &'a Cancellation,
    /// The last project load's check-target enumeration: empty when no project
    /// build has published one for the project the session serves now, and
    /// **also** empty when the last one enumerated nothing. Both plan over no
    /// targets, which is the honest reading of each.
    project_targets: &'a [PathBuf],
    /// The check depth this session's workspace pull runs at.
    profile: CheckProfile,
    id: RequestId,
    params: &'a lsp_types::WorkspaceDiagnosticParams,
    sender: &'a Sender,
    /// The session's trace policy, for the one scope announcement a partial
    /// pull makes.
    trace: Option<&'a TracePolicy>,
    /// The session's announcement state, so a repeated pull of the same
    /// degraded project is not repeated to the client.
    publication: &'a Mutex<WorkspacePublication>,
}

/// The `$/progress` notification method: the one method work-done progress and
/// partial results are delivered under.
const PROGRESS_METHOD: &str = "$/progress";

/// The `$/progress` sink of one workspace pull.
///
/// Work-done events go under the request's `workDoneToken` and partial-result
/// chunks under its `partialResultToken`; a token the client did not send means
/// that stream is not emitted at all. The sink never blocks the compute: the
/// notifications travel through the same channel the response does.
struct WorkspaceProgressSink {
    sender: Sender,
    work_done: Option<lsp_types::ProgressToken>,
    partial: Option<lsp_types::ProgressToken>,
    /// Whether this sink's work-done stream has already been **ended**.
    ///
    /// LSP 3.17 requires `Begin`/`Report`/`End` to be balanced, and this server
    /// already promises the `End` on the completed and the cancelled path
    /// ([`WorkspaceProgress::End`]). The promise had exactly one hole: a pull
    /// that panicked mid-stream kept the client's progress indicator open
    /// forever, because the request layer contained the panic and the report
    /// never reached its own closing `End`.
    ///
    /// The stream is therefore owned rather than merely emitted: whoever closes
    /// it flips this, and the sink's `Drop` closes whatever is still open. The
    /// end is emitted **once** on every path, which is a property of the owner
    /// rather than of each path remembering.
    work_done_ended: bool,
}

impl WorkspaceProgressSink {
    fn send_progress(&self, token: &lsp_types::ProgressToken, value: serde_json::Value) {
        let params = serde_json::json!({ "token": token, "value": value });
        let _ = self
            .sender
            .send(Message::Notification(lsp_server::Notification::new(
                PROGRESS_METHOD.to_string(),
                params,
            )));
    }

    fn work_done(&self, value: lsp_types::WorkDoneProgress) {
        if let Some(token) = &self.work_done {
            let value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
            self.send_progress(token, value);
        }
    }

    /// End this sink's work-done stream, at most once per pull.
    fn end_work_done(&mut self, message: String) {
        if self.work_done_ended {
            return;
        }
        self.work_done_ended = true;
        self.work_done(lsp_types::WorkDoneProgress::End(
            lsp_types::WorkDoneProgressEnd {
                message: Some(message),
            },
        ));
    }
}

impl Drop for WorkspaceProgressSink {
    /// Close a stream a pull never got to close itself.
    ///
    /// The wording names the outcome honestly rather than claiming a complete
    /// report: this sink is dropping with work still open, which means the pull
    /// did not finish. The normal and cancelled paths have already ended the
    /// stream by the time this runs, so there is nothing to send for them.
    fn drop(&mut self) {
        if self.work_done_ended {
            return;
        }
        self.end_work_done(
            "workspace diagnostics: the pull ended before its report was complete".to_string(),
        );
    }
}

impl crate::features::diagnostics::WorkspaceSink for WorkspaceProgressSink {
    fn progress(&mut self, progress: crate::features::diagnostics::WorkspaceProgress) {
        match progress {
            crate::features::diagnostics::WorkspaceProgress::Begin { total } => {
                self.work_done(lsp_types::WorkDoneProgress::Begin(
                    lsp_types::WorkDoneProgressBegin {
                        title: "ArkTS workspace diagnostics".to_string(),
                        cancellable: Some(true),
                        message: Some(format!("planning {total} project file(s)")),
                        percentage: Some(0),
                    },
                ));
            }
            crate::features::diagnostics::WorkspaceProgress::Report { checked, total } => {
                self.work_done(lsp_types::WorkDoneProgress::Report(
                    lsp_types::WorkDoneProgressReport {
                        cancellable: Some(true),
                        message: Some(format!("{checked}/{total} files")),
                        percentage: Some(progress_percentage(checked, total)),
                    },
                ));
            }
            crate::features::diagnostics::WorkspaceProgress::End { message } => {
                self.end_work_done(message);
            }
        }
    }

    fn chunk(&mut self, reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>) {
        if let Some(token) = &self.partial {
            let value = serde_json::to_value(lsp_types::WorkspaceDiagnosticReportPartialResult {
                items: reports,
            })
            .unwrap_or(serde_json::Value::Null);
            self.send_progress(token, value);
        }
    }
}

/// The work-done percentage of `checked` of `total` targets, clamped to
/// `[0, 100]` (the protocol's range) and never dividing by zero.
fn progress_percentage(checked: usize, total: usize) -> u32 {
    if total == 0 {
        return 100;
    }
    let percentage = checked.saturating_mul(100) / total;
    percentage.min(100) as u32
}

/// Answer one `workspace/diagnostic`: the session's cancellation/expiry/answer
/// boundary around the pure plan and streaming assembly in
/// [`crate::features::routing`].
///
/// The plan, the per-document route, the `Full`/`Unchanged` decision, the
/// partial-result boundary and the configuration half are the routing owner's;
/// what stays here is the session's: the cancellation token and its claim, the
/// progress sink that writes `$/progress`, the stale-revision guard, the
/// per-session announcement state, and the response envelope.
fn workspace_diagnostic_response(pull: &WorkspacePull<'_>) -> Response {
    let id = pull.id.clone();
    if pull.cancels.is_cancelled(&id) {
        pull.cancels.finish(&id);
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    let mut sink = WorkspaceProgressSink {
        sender: pull.sender.clone(),
        work_done: pull
            .params
            .work_done_progress_params
            .work_done_token
            .clone(),
        partial: pull
            .params
            .partial_result_params
            .partial_result_token
            .clone(),
        work_done_ended: false,
    };
    let streaming = pull
        .params
        .partial_result_params
        .partial_result_token
        .is_some();
    let is_cancelled = || pull.cancels.is_cancelled(&id);
    let outcome = crate::features::routing::workspace_diagnostic_streaming(
        pull.snapshot,
        pull.project_targets,
        pull.params,
        // The session's check depth: a detached session plans the
        // editor's open buffers as syntax-only targets.
        pull.profile,
        streaming,
        &mut sink,
        &is_cancelled,
    );
    if pull.cancels.finish(&id) || outcome.cancelled {
        return error_response(id, ErrorCode::RequestCanceled, "request cancelled");
    }
    if let Some(reason) = stale_reason(pull.snapshot, pull.current_revision) {
        return error_response(
            id,
            ErrorCode::ContentModified,
            format!("document content changed: {reason}"),
        );
    }
    // The scope statement, for the client's log. It is traced only when the
    // report is **partial** *and* this session has not already announced that
    // same completeness: a client may legally re-pull an unchanged degraded
    // project, and repeating the identical sentence on every pull is noise, not
    // information. The key is the structured completeness, so an
    // unrelated edit announces nothing while a changed axis announces again; a
    // whole-project report clears the record so a later degradation is
    // announced again. A pull computed from an older revision than the
    // announced one is a stale answer and never speaks for the session. The
    // work-done `End` message still carries *this* pull's own sentence for a
    // client that asked for progress. Bounded like every other trace.
    let announce = {
        let revision = pull.current_revision.load(Ordering::Acquire);
        pull.publication
            .lock()
            .expect("workspace publication state")
            .should_publish(outcome.completeness, revision)
    };
    if let (true, Some(policy)) = (announce, pull.trace) {
        trace(policy, outcome.completeness.summary());
    }
    response_value(
        id,
        lsp_types::WorkspaceDiagnosticReportResult::Report(lsp_types::WorkspaceDiagnosticReport {
            items: outcome.reports,
        }),
    )
}
/// [`PooledPrepared::warrant`] for both rename entry points: the gate's own
/// first decision (`features::rename::index_first_is_warranted`), asked before
/// the published-input view is built so a complete table pays for neither.
/// Generic in the params because the answer does not read them.
fn index_first_warranted<P>(snapshot: &AnalysisSnapshot, _params: &P) -> bool {
    crate::features::rename::index_first_is_warranted(snapshot)
}

/// The declaring file a `prepareRename` must have the project table completed
/// at before it can advertise the position (roadmap `R2-RENAME-INDEX-FIRST`);
/// `None` when the request needs no whole-project table.
fn prepare_rename_index_first(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::TextDocumentPositionParams,
) -> Option<PrepareStep> {
    let uri = params.text_document.uri.to_string();
    if let Some(path) =
        crate::features::rename::index_first_path(snapshot, published, &uri, params.position)
    {
        return Some(PrepareStep::Project(path));
    }
    // An app-resource rename enumerates uses across the whole file table, so it
    // needs the project table complete just like a cross-document symbol rename
    // The navigation gate answers `None` for a resource caret; the
    // resource half asks for the one bounded attempt here.
    if !published.snapshot().project_inputs_complete()
        && crate::features::resource::is_resource_caret(snapshot, &uri, params.position)
    {
        return uri_to_path(&uri).map(PrepareStep::Project);
    }
    None
}

/// The declaring file a `rename` must have the project table completed at
/// before it can answer (roadmap `R2-RENAME-INDEX-FIRST`); `None` when the
/// request needs no whole-project table.
fn rename_index_first(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::RenameParams,
) -> Option<PrepareStep> {
    let uri = params.text_document_position.text_document.uri.to_string();
    let position = params.text_document_position.position;
    if let Some(path) =
        crate::features::rename::index_first_path(snapshot, published, &uri, position)
    {
        return Some(PrepareStep::Project(path));
    }
    // See `prepare_rename_index_first`: an app-resource caret needs the whole
    // project table before its edit set can be proven complete.
    if !published.snapshot().project_inputs_complete()
        && crate::features::resource::is_resource_caret(snapshot, &uri, position)
    {
        return uri_to_path(&uri).map(PrepareStep::Project);
    }
    None
}

/// [`PooledPrepared::warrant`] for the position-based capabilities that can
/// need the project file table (`definition`, `references`, `hover`,
/// `signatureHelp`, `documentHighlight`, `codeAction`).
///
/// It is the condition the rename gate uses as well
/// ([`crate::features::rename::index_first_is_warranted`]) and it is asked
/// before the published-input view is built, so a request whose table is
/// already complete pays for neither the view nor the gate. The load itself is
/// bounded to **one attempt per host revision**
/// ([`AnalysisHost::prepare_project_answer`]): a project this budget cannot
/// complete is walked once per state, not once per request.
///
/// [`AnalysisHost::prepare_project_answer`]: crate::analysis::host::AnalysisHost::prepare_project_answer
fn project_first_warranted<P>(snapshot: &AnalysisSnapshot, _params: &P) -> bool {
    !snapshot.project_inputs_complete()
}

/// A capability whose answer needs no project-first preparation: the inlay
/// hints read only published facts and fail closed on an unpublished target.
fn no_project_preparation<P>(_snapshot: &AnalysisSnapshot, _params: &P) -> bool {
    false
}

/// The preparation [`no_project_preparation`] disables. The executor's
/// signature requires one; a refused warrant means it is never called.
fn no_prepare_step<P>(
    _snapshot: &AnalysisSnapshot,
    _published: &PublishedContext<'_>,
    _params: &P,
) -> Option<PrepareStep> {
    None
}

/// The declaring file one bounded attempt must publish before a position-based
/// query can answer: the queried document itself.
///
/// The attempt seeds that file's reachable closure first and then enumerates
/// the project within one [`crate::analysis::loader::LoadBudget`], so an import
/// target, a package entry or an SDK declaration the query needs is published
/// **before** the pure compute runs. A path the budget could not publish stays
/// unpublished: the query then answers a fail-closed miss and the snapshot's
/// own completeness reports the gap, instead of the read this gate exists to
/// prevent (`R1-NO-QUERY-IO`).
///
/// `published` is the read-free lower bound. When it already proves the table
/// complete there is nothing to earn, exactly as the rename gate decides; it
/// can never prove *more* than the real snapshot, so a `None` here never skips
/// a load the query needed.
fn project_first_path(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    uri: &str,
) -> Option<PrepareStep> {
    if !project_first_warranted::<()>(snapshot, &()) {
        return None;
    }
    if published.snapshot().project_inputs_complete() {
        return None;
    }
    uri_to_path(uri).map(PrepareStep::Project)
}

/// [`PooledPrepared::warrant`] for the import-surface capabilities
/// (`completion`, `codeAction`): it always takes the gate, because either
/// request can need a module the published inputs do not hold — the SDK surface
/// behind an auto-import candidate, or a specifier the user has just typed. The
/// gate itself is read-free and bounded (one anchor top-up per revision, one
/// SDK-surface attempt per project state), and a request whose inputs are
/// already published performs no read at all.
fn import_surface_warranted<P>(_snapshot: &AnalysisSnapshot, _params: &P) -> bool {
    true
}

/// The document a completion request's import surface is anchored at.
///
/// The anchor is the queried document: its own not-yet-published import
/// targets are what a specifier typed since the last request needs, and the
/// SDK surface does not depend on the anchor at all.
fn prepare_import_completion(
    _snapshot: &AnalysisSnapshot,
    _published: &PublishedContext<'_>,
    params: &lsp_types::CompletionParams,
) -> Option<PrepareStep> {
    let uri = params.text_document_position.text_document.uri.to_string();
    uri_to_path(&uri).map(PrepareStep::ImportSurface)
}

/// The project-table step for a document URI, when the table needs completing.
fn project_step(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    uri: &str,
) -> Option<PrepareStep> {
    project_first_path(snapshot, published, uri)
}

fn prepare_project_definition(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::GotoDefinitionParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_project_call_hierarchy_prepare(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::CallHierarchyPrepareParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_project_call_hierarchy_incoming(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::CallHierarchyIncomingCallsParams,
) -> Option<PrepareStep> {
    project_step(snapshot, published, params.item.uri.as_str())
}

fn prepare_project_call_hierarchy_outgoing(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::CallHierarchyOutgoingCallsParams,
) -> Option<PrepareStep> {
    project_step(snapshot, published, params.item.uri.as_str())
}

fn prepare_type_hierarchy_prepare(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::TypeHierarchyPrepareParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_type_hierarchy_supertypes(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::TypeHierarchySupertypesParams,
) -> Option<PrepareStep> {
    project_step(snapshot, published, params.item.uri.as_str())
}

fn prepare_type_hierarchy_subtypes(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::TypeHierarchySubtypesParams,
) -> Option<PrepareStep> {
    project_step(snapshot, published, params.item.uri.as_str())
}

fn prepare_project_document_link(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::DocumentLinkParams,
) -> Option<PrepareStep> {
    let uri = params.text_document.uri.to_string();
    project_step(snapshot, published, &uri)
}

/// [`PooledPrepared::cold_gate`] for `textDocument/references`:
/// the request's provable class, read from its captured snapshot before any
/// preparation (see [`crate::features::references::cold_gate`]).
fn references_cold_gate(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::ReferenceParams,
) -> crate::features::references::ReferencesGate {
    let position = params.text_document_position.position;
    crate::features::references::cold_gate(
        snapshot,
        params.text_document_position.text_document.uri.as_str(),
        position,
    )
}

fn prepare_project_references(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::ReferenceParams,
) -> Option<PrepareStep> {
    let uri = params.text_document_position.text_document.uri.to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_project_hover(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::HoverParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_project_document_highlight(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::DocumentHighlightParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

fn prepare_project_signature_help(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::SignatureHelpParams,
) -> Option<PrepareStep> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    project_step(snapshot, published, &uri)
}

/// The project-table step for `workspace/willRenameFiles`: the importers of
/// every file in the request are enumerated from the whole file table, so the
/// old file of the first usable rename anchors the same bounded project load
/// the position queries use. `None` when the published table already proves
/// itself complete or the request names no readable file URI.
fn prepare_will_rename_files(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::RenameFilesParams,
) -> Option<PrepareStep> {
    if published.snapshot().project_inputs_complete() {
        return None;
    }
    if !project_first_warranted::<lsp_types::RenameFilesParams>(snapshot, params) {
        return None;
    }
    params
        .files
        .iter()
        .find_map(|file| uri_to_path(&file.old_uri).or_else(|| uri_to_path(&file.new_uri)))
        .map(PrepareStep::Project)
}

/// The two state-owner preparations a `codeAction` needs, anchored at the
/// queried document: the project table when it still needs completing (the
/// candidate can be a project-file export) and always the import surface (the
/// candidate can be an SDK or `oh_modules` export the surface has not published
/// yet). The import-surface half is what a fresh session otherwise only earns
/// from a prior completion request.
fn prepare_code_action(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::CodeActionParams,
) -> Option<PrepareStep> {
    let uri = params.text_document.uri.to_string();
    let anchor = uri_to_path(&uri)?;
    match project_first_path(snapshot, published, &uri) {
        Some(PrepareStep::Project(path)) => Some(PrepareStep::ProjectAndImportSurface(path)),
        // No project step is owed (the table already proves itself); the import
        // surface still gets its one bounded chance to publish.
        _ => Some(PrepareStep::ImportSurface(anchor)),
    }
}

/// [`PooledPrepared`]'s compute is fallible because a rename can refuse; the
/// infallible position-based capabilities keep their routed pure answer wrapped
/// in `Ok`, so the answer shape is identical whether a request ran through the
/// gate or the plain pooled path. The assembly for every entry is
/// [`crate::features::routing`]'s; this gate only wraps its answer.
fn compute_definition_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::GotoDefinitionParams,
) -> Result<Option<lsp_types::GotoDefinitionResponse>, RequestFailure> {
    Ok(routing::document_definition(snapshot, params))
}

fn compute_hover_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::HoverParams,
    markup: lsp_types::MarkupKind,
) -> Result<Option<lsp_types::Hover>, RequestFailure> {
    Ok(routing::document_hover(snapshot, params, markup))
}

fn compute_document_highlight_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::DocumentHighlightParams,
) -> Result<Vec<lsp_types::DocumentHighlight>, RequestFailure> {
    Ok(routing::document_highlights(snapshot, params))
}

fn compute_code_actions_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::CodeActionParams,
) -> Result<Vec<lsp_types::CodeAction>, RequestFailure> {
    // The only action this capability produces is the automatic-import
    // quickfix, so its answer is a whole-project candidate list like
    // completion's and takes the same generation gate: a `Failed`/`Cancelled`
    // table must not offer a silently short set of imports.
    if let Some(refusal) = whole_project_refusal(snapshot) {
        return Err(refusal);
    }
    Ok(routing::document_code_actions(snapshot, params))
}

/// The protocol failure a rename's pure refusal maps to.
///
/// The refusal itself is [`crate::features::rename`]'s: a malformed request
/// (`InvalidRename`) or a well-formed request this snapshot cannot answer
/// without leaving an importer behind (`IncompleteProject`). Only the LSP error
/// code is the session's, because the code is the protocol's vocabulary.
/// The protocol failure a call-hierarchy refusal maps to: an incomplete table,
/// a stale item, a cancelled request or a budget overrun.
fn call_hierarchy_failure(
    error: crate::features::call_hierarchy::CallableUnavailable,
) -> RequestFailure {
    RequestFailure {
        code: ErrorCode::RequestFailed,
        message: error.message,
    }
}

/// The protocol failure an implementation query's explicit refusal maps to.
fn implementation_failure(
    error: crate::features::navigation_targets::NavigationUnavailable,
) -> RequestFailure {
    RequestFailure {
        code: ErrorCode::RequestFailed,
        message: error.message,
    }
}

fn type_hierarchy_failure(
    error: crate::features::type_hierarchy::TypeHierarchyUnavailable,
) -> RequestFailure {
    RequestFailure {
        code: ErrorCode::RequestFailed,
        message: error.message,
    }
}

/// `workspace/willRenameFiles`'s refusal: the snapshot's file table is not
/// proven whole, so a partial edit set is not answered.
fn file_rename_failure(error: crate::features::file_rename::FileRenameError) -> RequestFailure {
    RequestFailure {
        code: ErrorCode::RequestFailed,
        message: error.to_string(),
    }
}

fn rename_failure(error: crate::features::rename::RenameError) -> RequestFailure {
    use crate::features::rename::{InvalidRename, RenameError};

    match error {
        // A malformed request: not an identifier, a reserved word under the
        // caret.
        RenameError::Invalid(InvalidRename(message)) => RequestFailure {
            code: ErrorCode::InvalidParams,
            message,
        },
        // A well-formed request this snapshot cannot answer safely: the edit
        // could leave an importer outside the project file table behind
        // (the fail-closed rename rule).
        RenameError::IncompleteProject(project) => RequestFailure {
            code: ErrorCode::RequestFailed,
            message: project.0,
        },
    }
}

/// The refusal a whole-project capability returns when the host's project file
/// table is not in a state where such an answer can be earned.
///
/// This is the completion half of the generation contract:
/// [`LoadGeneration`](crate::analysis::snapshot::LoadGeneration) says whether
/// the host is serving a finished generation, and a capability whose answer is
/// a *whole-project* answer must refuse rather than present the partial table
/// it happens to hold.
///
/// # Why an explicit error and not `isIncomplete`
///
/// `isIncomplete` is the honest answer for a table that is *complete as far as
/// the host knows* but may be missing a candidate: the client recomputes on the
/// next keystroke. It is the wrong answer for a build that **cannot** finish —
/// a load past the total budget, or a cancelled one — because recomputing will
/// never change it, and the flag does not tell the client why the list is
/// short.
///
/// So the states are distinguished, and the choice is stated rather than
/// implied:
///
/// * [`LoadGeneration::Building`](crate::analysis::snapshot::LoadGeneration::Building)
///   is **waited on**: completion is an interactive capability, and a build the
///   host is actively advancing will finish. [`ServerState::advance_project_build`]
///   steps it up to `build_steps_per_request` times *before* the capability
///   runs, so a request that arrives mid-build waits for a bounded number of
///   steps and then answers from the finished generation. If the bound is
///   reached and the build is **still** running — a project whose every batch
///   is larger than the wait — the request is refused with the same
///   `Building` reason rather than answered over the partial table, so the wait
///   is bounded and the answer is never a silently partial one.
/// * [`LoadGeneration::Failed`](crate::analysis::snapshot::LoadGeneration::Failed)
///   and [`Cancelled`](crate::analysis::snapshot::LoadGeneration::Cancelled) are
///   **refused** with [`ErrorCode::RequestFailed`]: the build is over and did
///   not produce a whole table, and no amount of recomputation will.
/// * [`LoadGeneration::NotAttempted`](crate::analysis::snapshot::LoadGeneration::NotAttempted)
///   answers normally: the behavior a host that never preloaded depends on, and
///   the reason the existing host and completion test surface stays meaningful.
///
/// # What is deliberately left answering
///
/// `definition`, `references`, `hover`, `documentHighlight` and
/// `signatureHelp` are *not* routed through this refusal. Their answers are
/// position-local resolutions that fail **closed** over an unpublished table —
/// `definition` on an import whose target was never published answers the
/// in-file binding, never a fabricated location in a file no load read — which
/// is the `R1-NO-QUERY-IO` contract this crate has pinned. A
/// refusal would withdraw the in-file half of those answers too, and the
/// fail-closed half already never presents a project-wide set as complete.
/// `rename` refuses on an incomplete table through its own, more specific
/// error (`features::rename`), which names the table and the truncation.
fn whole_project_refusal(snapshot: &AnalysisSnapshot) -> Option<RequestFailure> {
    if snapshot.whole_project_answers_allowed() {
        return None;
    }
    let reason = snapshot.whole_project_refusal()?;
    Some(RequestFailure {
        code: ErrorCode::RequestFailed,
        message: format!(
            "refused a whole-project answer: {reason}. The server keeps serving the last \
             complete generation for in-file answers; run `arkts/reloadProject` (or fix the \
             project so it fits the configured project budget) and retry."
        ),
    })
}

/// [`PooledPrepared`]'s compute for completion.
///
/// The one change from the routed pure answer ([`routing::document_completion`])
/// is the generation gate ([`whole_project_refusal`]): a `Failed`/`Cancelled`
/// generation is refused explicitly instead of answered over a table that can
/// never be the whole project. Every other state — including `NotAttempted`, and
/// including `Building` once the host has advanced the build — answers exactly
/// as before. The completeness verdict itself stays in `features::routing`
/// (source outcome + resource half) and the owners it calls.
fn compute_completion_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::CompletionParams,
) -> Result<lsp_types::CompletionList, RequestFailure> {
    if let Some(refusal) = whole_project_refusal(snapshot) {
        return Err(refusal);
    }
    Ok(routing::document_completion(snapshot, params))
}

fn compute_semantic_tokens_range_prepared(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::SemanticTokensRangeParams,
) -> Result<Option<lsp_types::SemanticTokensRangeResult>, RequestFailure> {
    Ok(super::semantic_tokens::range_tokens(snapshot, params))
}

/// The preparation gate for every semantic-token request: the anchor's import
/// targets (an import binding's colour is its target's identity) and the SDK
/// ambient surface (an ambient name's colour is its SDK declaration) must be
/// published before the pure compute runs. The project table is completed first
/// when it needs it, exactly as code action does, because an import target may
/// be a project file the table has not enumerated.
fn prepare_semantic_tokens(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::SemanticTokensParams,
) -> Option<PrepareStep> {
    prepare_semantic_tokens_uri(snapshot, published, params.text_document.uri.as_str())
}

fn prepare_semantic_tokens_delta(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::SemanticTokensDeltaParams,
) -> Option<PrepareStep> {
    prepare_semantic_tokens_uri(snapshot, published, params.text_document.uri.as_str())
}

fn prepare_semantic_tokens_range(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    params: &lsp_types::SemanticTokensRangeParams,
) -> Option<PrepareStep> {
    prepare_semantic_tokens_uri(snapshot, published, params.text_document.uri.as_str())
}

fn prepare_semantic_tokens_uri(
    snapshot: &AnalysisSnapshot,
    published: &PublishedContext<'_>,
    uri: &str,
) -> Option<PrepareStep> {
    let anchor = uri_to_path(uri)?;
    match project_first_path(snapshot, published, uri) {
        Some(PrepareStep::Project(path)) => Some(PrepareStep::ProjectAndImportSurface(path)),
        _ => Some(PrepareStep::ImportSurface(anchor)),
    }
}

fn response_value(id: RequestId, value: impl serde::Serialize) -> Response {
    match serde_json::to_value(value) {
        Ok(value) => Response::new_ok(id, value),
        Err(error) => error_response(
            id,
            ErrorCode::InternalError,
            format!("failed to serialize response: {error}"),
        ),
    }
}

/// Protocol contract tests (design §8.4) for the one promise they can only make
/// here: a panic does not cross the request boundary.
///
/// The shared protocol harness (`arkts-lsp-test-support`) drives the real
/// dispatcher over `Connection::memory()`, but it links the library *without*
/// `cfg(test)`, so it cannot reach [`PANIC_METHOD`] — a production build must
/// not carry a request that panics. The panicking capability therefore lives in
/// this crate's own test build, and the tests that need it live beside it. They
/// keep the harness's discipline: an in-memory connection, one message in and
/// one message out, no sleeps and no scheduler timing.
#[cfg(test)]
mod tests {
    use crate::resolution::sdk::SdkModel;
    use crate::server::pool::PoolBudget;
    use std::path::{Path, PathBuf};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::Connection;

    use crate::base_db::FsLoaderIo;

    use super::*;

    /// How long one expected message is waited for.
    ///
    /// A failure detector, not a synchronisation delay: a live server answers
    /// as soon as it has an answer, and only the bug these tests pin (a request
    /// whose response was never sent) waits at all.
    const MESSAGE_WAIT: Duration = Duration::from_secs(30);

    /// How long a session is given to answer a request it is never going to
    /// answer. Only the "nothing was published from a torn host" assertions wait
    /// this long; everything else waits for a real message instead.
    const SILENCE_WAIT: Duration = Duration::from_millis(500);

    #[test]
    fn retaining_an_untitled_key_preserves_its_private_input_charge() {
        let budget = private_inputs::Budget::new(8);
        let lease = budget.project();
        let key = private_inputs::uri_key("untitled:Untitled-1");
        let text = crate::text::FileText::from_shared(Arc::from("untitled"));
        lease.admit(&key, &text).unwrap();
        assert_eq!(budget.stats().active_input_bytes, 8);

        lease.retain(&[key]);
        assert_eq!(budget.stats().active_input_bytes, 8);
    }

    #[test]
    fn publishing_an_untitled_document_does_not_canonicalize_an_alias() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, _client) = Connection::memory();
        let mut state = unproven_session(&config, Arc::clone(&io), &server);
        state.publish_revision();
        let canonical_before = io.canonical_dirs();

        let uri = "untitled:Untitled-1";
        let document = Document::from_lsp(uri, "arkts", 1, "struct Untitled {}");
        state
            .project
            .private_inputs
            .admit(&private_inputs::uri_key(uri), document.file_text())
            .expect("the untitled document fits the private-input budget");
        let retained_before = state.project.private_inputs.stats().active_input_bytes;
        state.project.host.open(document);
        state.publish_revision();

        assert_eq!(
            io.canonical_dirs(),
            canonical_before,
            "an untitled retention key is not a physical alias path"
        );
        assert_eq!(
            state.project.private_inputs.stats().active_input_bytes,
            retained_before,
            "publication retains the open untitled buffer's charge"
        );
    }

    /// The revision guard, directly: a posting built for one snapshot must be
    /// discarded for any other, and an empty or poisoned slot discards it too.
    /// This is the pairing the request table relies on (, finding ③
    /// noted it had no test).
    #[test]
    fn a_posting_of_another_revision_is_discarded() {
        let slot: PostingSlot = Arc::new(Mutex::new(Some(
            crate::index::persistent_host::PostingSnapshot::new(
                Arc::new(crate::index::OccurrencePosting::default()),
                7,
            ),
        )));
        assert!(
            posting_at_revision(&slot, 7).is_some(),
            "the captured revision reads the posting"
        );
        assert!(
            posting_at_revision(&slot, 8).is_none(),
            "another revision must fall back to the live enumeration"
        );
        *slot.lock().expect("the slot lock") = None;
        assert!(
            posting_at_revision(&slot, 7).is_none(),
            "an empty slot answers no posting"
        );
    }

    /// The documentation says a **poisoned** slot is discarded like an empty
    /// one. Nothing tested that half, so a consumer that turned a poisoned lock
    /// into a panic — or recovered a value from a half-written guard — kept the
    /// claim unearned.
    ///
    /// The poisoning is deterministic: one thread takes the lock, panics while
    /// holding it, and is joined. No sleep and no polling is involved, and the
    /// slot is this test's own `Arc<Mutex<_>>`, so no other test can inherit the
    /// poisoned state.
    #[test]
    fn a_posting_of_a_poisoned_slot_is_discarded() {
        let slot: PostingSlot = Arc::new(Mutex::new(Some(
            crate::index::persistent_host::PostingSnapshot::new(
                Arc::new(crate::index::OccurrencePosting::default()),
                7,
            ),
        )));
        let poisoner = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || {
                let _guard = slot.lock().expect("the slot lock");
                panic!("poison the posting slot");
            })
        };
        assert!(
            poisoner.join().is_err(),
            "the poisoning thread panicked while holding the slot lock"
        );
        assert!(
            slot.is_poisoned(),
            "the slot lock must actually be poisoned, or this test proves nothing"
        );
        assert!(
            posting_at_revision(&slot, 7).is_none(),
            "a poisoned slot answers no posting: the consumer falls back to the live enumeration"
        );
    }

    /// The project the session under test serves: the diagnostics fixture the
    /// protocol tests use, so the tests need no fixture of their own.
    fn fixture_project() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
    }

    fn fixture_document() -> PathBuf {
        fixture_project().join("entry/src/main/ets/pages/Index.ets")
    }

    /// The scope a session over `config`'s configured root resolves to
    ///
    /// The fixture root is a project, so this attaches; the tests that build a
    /// [`ServerState`] by hand decide the same scope the `run` path would, and
    /// then assert against the state it produced.
    fn configured_scope(config: &ServerConfig) -> ScopeReport {
        let policy = config.discovery();
        resolve_scope(
            config.workspace_roots(),
            WorkspaceSource::Configured,
            &policy,
        )
        .expect("the fixture workspace resolves")
        .1
    }

    /// Copy the diagnostics fixture project into `root`, so a test can change
    /// the project between two builds without touching the shared fixture.
    fn copy_fixture_project(root: &Path) {
        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).expect("create the destination directory");
            for entry in std::fs::read_dir(from).expect("read the fixture directory") {
                let entry = entry.expect("a fixture directory entry");
                let target = to.join(entry.file_name());
                if entry.file_type().expect("a fixture file type").is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), &target).expect("copy a fixture file");
                }
            }
        }
        copy_tree(&fixture_project(), root);
    }

    /// A session with the persistent index **on**, driven to the terminal project
    /// publication: the state in which [`ServerState::refresh_persistent_index`]
    /// has run and published the generation's posting.
    ///
    /// The state is the production state owner, not a feature-level stand-in:
    /// the build's terminal step ([`ServerState::publish_finished_build`]) calls
    /// the real refresh, and the returned slot is the one the real request table
    /// captures.
    fn indexed_session(project: &Path) -> (tempfile::TempDir, Connection, Connection, ServerState) {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_persistent_index(true);
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(
            state.project.host.project_inputs_complete(),
            "the fixture's terminal publication proves its module table"
        );
        let revision = state.project.host.revision();
        assert!(
            state.wait_for_persistent_index(revision),
            "the observer finishes the publication's index observation"
        );
        (temp, server, client, state)
    }

    /// A test observation that holds the observer thread until released, so
    /// the handoff and the coalescing rules are observable without a sleep.
    struct HeldObserver {
        entered: crossbeam_channel::Sender<std::thread::ThreadId>,
        release: crossbeam_channel::Receiver<()>,
        /// The one release covers every later observation, so a coalesced
        /// follow-up does not wait for a second message.
        released: Arc<std::sync::atomic::AtomicBool>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::server::index_observer::Observer for HeldObserver {
        fn observe(
            &mut self,
            _snapshot: &AnalysisSnapshot,
        ) -> Option<crate::index::PersistentIndexStats> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = self.entered.send(std::thread::current().id());
            if !self
                .released
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = self.release.recv_timeout(Duration::from_secs(30));
            }
            Some(crate::index::PersistentIndexStats::default())
        }

        fn posting(&self) -> Option<crate::index::persistent_host::PostingSnapshot> {
            None
        }
    }

    /// A publication hands the snapshot to the observer thread and returns
    /// without hashing or encoding it: the state owner is never the thread
    /// that observes.
    #[test]
    fn a_publication_hands_the_index_observation_to_its_worker() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::clone(&calls),
            }),
            Arc::new(Mutex::new(None)),
        );
        let started = std::time::Instant::now();
        observer.request(&snapshot, None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the state owner only hands the snapshot over"
        );
        let worker = entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observer started");
        assert_ne!(
            worker,
            std::thread::current().id(),
            "observation runs on the observer thread, not the state owner"
        );
        release.send(()).expect("release the observation");
        assert!(
            observer.wait_observed(snapshot.revision, Duration::from_secs(30)),
            "the observation completes"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A snapshot that arrives while one observation is running replaces the
    /// queued one: derived state keeps only the newest capture.
    #[test]
    fn a_newer_publication_replaces_the_queued_index_observation() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::clone(&calls),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the first observation is running");
        observer.request(&snapshot, None);
        observer.request(&snapshot, None);
        release.send(()).expect("release the first observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while calls.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the queued newest capture is observed"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the running observation plus the newest queued one; the middle capture was dropped"
        );
    }

    /// A capture replaced before it ran is dropped by the observer thread, not
    /// by the publication that replaced it.
    #[test]
    fn a_replaced_index_capture_is_reclaimed_on_the_observer_thread() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        let worker = entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the first observation is running");
        let dropped_on = observer.request_counted(&snapshot);
        observer.request(&snapshot, None);
        release.send(()).expect("release the first observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let threads = loop {
            let threads = dropped_on.lock().expect("the drop record").clone();
            if !threads.is_empty() || std::time::Instant::now() >= deadline {
                break threads;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!threads.is_empty(), "the replaced capture was dropped");
        assert!(
            threads.iter().all(|thread| *thread == worker),
            "the replaced capture is reclaimed by the observer, not the state owner: {threads:?}"
        );
    }

    /// A panicking observation is contained and disables the observer: the
    /// session keeps serving, reports the index unavailable, and refuses
    /// further captures instead of reusing a possibly inconsistent index.
    #[test]
    fn a_panicking_index_observation_disables_the_observer_and_the_session_keeps_serving() {
        struct PanicOnce {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl crate::server::index_observer::Observer for PanicOnce {
            fn observe(
                &mut self,
                _snapshot: &AnalysisSnapshot,
            ) -> Option<crate::index::PersistentIndexStats> {
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(call != 0, "the first observation panics on purpose");
                Some(crate::index::PersistentIndexStats {
                    available: true,
                    ..crate::index::PersistentIndexStats::default()
                })
            }

            fn posting(&self) -> Option<crate::index::persistent_host::PostingSnapshot> {
                None
            }
        }
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(PanicOnce {
                calls: Arc::clone(&calls),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        assert!(
            observer.wait_observed(snapshot.revision, Duration::from_secs(30)),
            "the contained panic still advances the revision barrier"
        );
        let stats = observer.stats();
        assert!(
            !stats.available,
            "a failed observation publishes no generation"
        );
        assert!(
            stats
                .last_failure
                .as_deref()
                .is_some_and(|reason| reason.contains("panicked")),
            "the failure is reported, not hidden: {stats:?}"
        );
        observer.request(&snapshot, None);
        assert_eq!(
            observer.counters().refused,
            1,
            "a disabled observer refuses further captures"
        );
        assert_eq!(observer.pending_len(), 0);
        assert_eq!(observer.retired_len(), 0);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the panicking index is not reused for another observation"
        );
    }

    /// Shutdown joins the observer and reclaims a still-queued capture on the
    /// observer thread.
    #[test]
    fn shutdown_joins_the_index_observer_and_reclaims_the_queued_capture() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(NoopObserver),
            Arc::new(Mutex::new(None)),
        );
        let dropped_on = observer.request_counted(&snapshot);
        drop(observer);
        let threads = dropped_on.lock().expect("the drop record").clone();
        assert_eq!(
            threads.len(),
            1,
            "the queued capture is dropped exactly once"
        );
        assert_ne!(
            threads[0],
            std::thread::current().id(),
            "shutdown does not reclaim the queued capture on the caller"
        );
    }

    /// A publication storm while one observation is in flight keeps the
    /// retained captures bounded, and a hand-over never waits on the observer
    #[test]
    fn a_publication_storm_keeps_the_capture_queue_bounded() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observation is running");
        let mut slowest = Duration::ZERO;
        for _ in 0..50 {
            let started = std::time::Instant::now();
            observer.request(&snapshot, None);
            slowest = slowest.max(started.elapsed());
        }
        assert!(
            slowest < Duration::from_millis(200),
            "a hand-over is a queue replacement, not a wait on the observer or a retired drop: \
             slowest={slowest:?}"
        );
        assert_eq!(
            observer.retired_len(),
            crate::server::index_observer::RETIRED_CAPTURES,
            "retained captures are bounded by the budget"
        );
        let counters = observer.counters();
        assert_eq!(
            counters.replaced, 49,
            "every request after the first replaced one"
        );
        assert_eq!(
            counters.discarded, 0,
            "the overflow is handed to the reclaimer, not dropped by the publisher"
        );
        assert!(
            counters.retired_peak <= crate::server::index_observer::RETIRED_CAPTURES,
            "the retained high-water mark never exceeds the budget: {counters:?}"
        );
        let expected_reclaimed = 49 - crate::server::index_observer::RETIRED_CAPTURES as u64;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while observer.reclaimed() < expected_reclaimed {
            assert!(
                std::time::Instant::now() < deadline,
                "the reclaimer drains the overflow: {} of {expected_reclaimed}",
                observer.reclaimed()
            );
            std::thread::yield_now();
        }
        assert!(
            observer.reclaim_queue_len() <= crate::server::index_observer::RECLAIM_CAPTURES,
            "the reclaimer queue is bounded"
        );
        release.send(()).expect("release the observation");
        assert!(
            observer.wait_observed(snapshot.revision, Duration::from_secs(30)),
            "the newest capture is observed"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while observer.retired_len() != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the observer drains the queue: {} retained",
                observer.retired_len()
            );
            std::thread::yield_now();
        }
        assert_eq!(observer.retired_len(), 0, "the observer drains the queue");
    }

    /// The reclaimer absorbs overflow drops: a storm with slow drops never
    /// blocks the publisher on a generation's `Drop`, and its queue stays
    /// bounded.
    #[test]
    fn a_reclaimer_absorbs_overflow_drops_off_the_state_owner() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observation is running");
        // One overflow capture costs 300ms to drop. If the publisher waited
        // for the drop, the 20 hand-overs below would each block behind it.
        observer.request_with_drop_delay(&snapshot, Duration::from_millis(300));
        for _ in 0..4 {
            observer.request(&snapshot, None);
        }
        // The first storm request makes the delayed capture the overflow; wait
        // until the taker has moved it to the drop side.
        observer.request(&snapshot, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while observer.counters().taken_peak == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the taker moved the delayed capture to the drop side"
            );
            std::thread::yield_now();
        }
        let mut slowest = Duration::ZERO;
        for _ in 0..20 {
            let started = std::time::Instant::now();
            observer.request(&snapshot, None);
            slowest = slowest.max(started.elapsed());
        }
        assert!(
            slowest < Duration::from_millis(100),
            "a publisher hand-over never waits for the dropper: slowest={slowest:?}"
        );
        assert_eq!(
            observer.counters().discarded,
            0,
            "no capture is dropped on the publisher while the reclaimer runs"
        );
        assert!(
            observer.reclaim_queue_len() <= crate::server::index_observer::RECLAIM_CAPTURES,
            "the hand-over queue is bounded"
        );
        assert!(
            observer.counters().taken_peak <= crate::server::index_observer::TAKEN_CAPTURES,
            "the taken-not-dropped budget is respected"
        );
        assert!(
            observer.pending_reclaim_drops() <= crate::server::index_observer::TAKEN_CAPTURES,
            "the drop side is bounded"
        );
        release.send(()).expect("release the observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while observer.retired_len() != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the observer drains its queue: {} retained",
                observer.retired_len()
            );
            std::thread::yield_now();
        }
        assert_eq!(observer.retired_len(), 0, "the observer drains its queue");
    }

    /// A panicking `Drop` is contained: the reclaimer closes, a later
    /// hand-over does not wait on `space`, and the capture is forgotten rather
    /// than dropped on the state owner.
    #[test]
    fn a_reclaimer_contains_a_drop_panic_and_refuses_further_handovers() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observation is running");
        observer.request_with_panic_drop(&snapshot);
        for _ in 0..4 {
            observer.request(&snapshot, None);
        }
        // Make the panic capture the overflow.
        observer.request(&snapshot, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !observer.reclaimer_panicked() {
            assert!(
                std::time::Instant::now() < deadline,
                "the reclaimer contained the panicking drop"
            );
            std::thread::yield_now();
        }
        let started = std::time::Instant::now();
        observer.request_with_panic_drop(&snapshot);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "a closed reclaimer does not leave submit waiting on `space`: {:?}",
            started.elapsed()
        );
        assert!(
            observer.counters().forgotten >= 1,
            "the refused capture is forgotten (counted), not dropped on the state owner"
        );
        release.send(()).expect("release the observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
    }

    /// Session shutdown does not wait for an in-progress huge drop: the taker
    /// is joined and the dropper detached.
    #[test]
    fn reclaimer_shutdown_is_bounded_by_the_taker_not_the_drop() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::with_observer(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observation is running");
        observer.request_with_drop_delay(&snapshot, Duration::from_millis(500));
        for _ in 0..4 {
            observer.request(&snapshot, None);
        }
        observer.request(&snapshot, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while observer.counters().taken_peak == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the slow capture reached the drop side"
            );
            std::thread::yield_now();
        }
        release.send(()).expect("release the observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
        let started = std::time::Instant::now();
        drop(observer);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "shutdown is bounded by the hand-off, not the 500ms drop: {:?}",
            started.elapsed()
        );
    }

    /// Without a reclaimer thread, overflow falls back to the publisher and is
    /// counted.
    #[test]
    fn a_missing_reclaimer_falls_back_to_counted_publisher_drops() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let (entered, entered_rx) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let observer = crate::server::index_observer::IndexObserver::without_reclaimer_for_test(
            Box::new(HeldObserver {
                entered,
                release: release_rx,
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(Mutex::new(None)),
        );
        observer.request(&snapshot, None);
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the observation is running");
        for _ in 0..6 {
            observer.request(&snapshot, None);
        }
        assert!(
            observer.counters().discarded >= 1,
            "the fallback drop is explicit and counted"
        );
        release.send(()).expect("release the observation");
        assert!(observer.wait_observed(snapshot.revision, Duration::from_secs(30)));
    }

    /// An observer whose thread could not start refuses hand-overs instead of
    /// accumulating a queue nobody will drain.
    #[test]
    fn an_observer_without_a_worker_refuses_handovers() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let observer = crate::server::index_observer::IndexObserver::disabled_for_test();
        observer.request(&snapshot, None);
        assert_eq!(observer.pending_len(), 0, "nothing is queued");
        assert_eq!(observer.retired_len(), 0, "nothing is retired");
        assert_eq!(
            observer.counters().refused,
            1,
            "the refusal is counted, not silent"
        );
    }

    struct NoopObserver;

    impl crate::server::index_observer::Observer for NoopObserver {
        fn observe(
            &mut self,
            _snapshot: &AnalysisSnapshot,
        ) -> Option<crate::index::PersistentIndexStats> {
            None
        }

        fn posting(&self) -> Option<crate::index::persistent_host::PostingSnapshot> {
            None
        }
    }

    #[test]
    fn startup_without_an_import_surface_still_prepares_member_candidates() {
        let (_temp, _server, client, mut state) = indexed_session(&fixture_project());
        assert!(!state.project.host.has_import_surface_to_load());
        assert!(state.sdk_warmup_pending());
        let pool = TaskPool::new(1);
        state.start_sdk_warmup(&pool);
        assert!(!state.sdk_warmup_pending());
        assert!(state.project.preparation.running.is_none());
        let (done, completion) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || done.send(()).expect("sentinel"),
            || {},
        )
        .expect("sentinel queued");
        completion
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("warmup settled");
        drop(pool);
        assert!(
            state
                .project
                .host
                .snapshot()
                .member_candidate_stats()
                .first_preparations
                > 0
        );
        drop(client);
    }

    #[test]
    fn references_join_background_candidates_and_one_cancel_does_not_cancel_other_waiters() {
        let project = member_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let (uri, position, expected) = member_references(&state, project.path());
        let cancels = Cancellation::new();
        let pool = TaskPool::new(1);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let (entered, entry) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || {
                entered.send(()).unwrap();
                gate.recv_timeout(MESSAGE_WAIT).unwrap();
            },
            || {},
        )
        .unwrap();
        entry.recv_timeout(MESSAGE_WAIT).unwrap();
        for id in [1831, 1832] {
            assert!(dispatch_request(
                &mut state,
                &server,
                &cancels,
                &pool,
                &handlers,
                references_request(id, &uri, position)
            ));
        }
        assert_eq!(state.project.preparation.deferred.len(), 2);
        assert_eq!(
            state
                .project
                .host
                .snapshot()
                .member_candidate_stats()
                .first_preparations,
            0
        );
        cancels.cancel(&RequestId::from(1831));
        state.cancel_deferred(&server, &RequestId::from(1831));
        assert!(receive_response(&client, 1831).response_result.is_err());
        assert!(
            !state
                .project
                .preparation
                .candidates
                .as_ref()
                .unwrap()
                .cancellation
                .is_cancelled()
        );
        release.send(()).unwrap();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        assert_eq!(
            receive_response(&client, 1832).response_result.unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert!(state.project.preparation.deferred.is_empty());
        assert_eq!(
            state
                .project
                .host
                .snapshot()
                .member_candidate_stats()
                .first_preparations,
            1
        );
    }

    #[test]
    fn candidate_preparation_failure_and_timeout_release_waiters_without_retry() {
        for timed_out in [false, true] {
            let project = member_fixture_project();
            let (_temp, server, client, mut state) = indexed_session(project.path());
            let (uri, position, expected) = member_references(&state, project.path());
            let cancels = Cancellation::new();
            let pool = TaskPool::new(1);
            let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
            let (sender, completion) = crossbeam_channel::bounded(1);
            state.project.preparation.candidate_attempt = Some(state.project.host.revision());
            state.project.preparation.candidates = Some(CandidatePreparation {
                completion,
                cancellation: crate::cancel::CancelToken::new(),
                terminal: std::cell::Cell::new(None),
                autonomous: false,
                deadline: if timed_out { 0 } else { u64::MAX },
            });
            assert!(dispatch_request(
                &mut state,
                &server,
                &cancels,
                &pool,
                &handlers,
                references_request(1841, &uri, position)
            ));
            if !timed_out {
                drop(sender);
            }
            settle(&mut state, &server, &cancels, &pool, &handlers);
            assert_eq!(
                receive_response(&client, 1841).response_result.unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            assert!(state.project.preparation.deferred.is_empty());
            assert!(state.project.preparation.candidates.is_none());
            assert_eq!(
                state.project.preparation.candidate_outcome,
                Some(if timed_out {
                    CandidateSettlement::TimedOut
                } else {
                    CandidateSettlement::WorkerFailed
                })
            );
            assert_eq!(
                state
                    .project
                    .host
                    .snapshot()
                    .member_candidate_stats()
                    .first_preparations,
                0
            );
        }
    }

    #[test]
    fn editing_while_candidates_wait_discards_the_old_job_and_answers_the_new_oracle() {
        let project = member_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let old = state.project.host.snapshot();
        let (uri, position, _) = member_references(&state, project.path());
        let cancels = Cancellation::new();
        let pool = TaskPool::new(1);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let (entered, entry) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || {
                entered.send(()).unwrap();
                gate.recv_timeout(MESSAGE_WAIT).unwrap();
            },
            || {},
        )
        .unwrap();
        entry.recv_timeout(MESSAGE_WAIT).unwrap();
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(1851, &uri, position)
        ));
        let page = project.path().join("entry/src/main/ets/pages/Index.ets");
        let text = format!("// displaced\n{}", std::fs::read_to_string(&page).unwrap());
        state.project.host.open(Document::from_path(
            crate::text::path_to_uri(&page),
            &page,
            2,
            text,
        ));
        state.publish_revision();
        let (_, _, expected) = member_references(&state, project.path());
        release.send(()).unwrap();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        assert_eq!(
            receive_response(&client, 1851).response_result.unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(
            state.project.preparation.candidate_attempt,
            Some(state.project.host.revision())
        );
        assert_eq!(
            state.project.preparation.candidate_outcome,
            Some(CandidateSettlement::Prepared)
        );
        let fresh = state.project.host.snapshot();
        assert!(fresh.member_candidate_paths("sampleKey").is_some());
        assert!(old.member_candidate_paths("sampleKey").is_none());
        assert_eq!(fresh.member_candidate_stats().first_preparations, 1);
    }

    #[test]
    fn shutdown_cancels_active_candidate_preparation_and_releases_its_waiter_and_pins() {
        let project = member_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let (uri, position, _) = member_references(&state, project.path());
        let cancels = Cancellation::new();
        let pool = TaskPool::new(1);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let guard = state.project.sdk_warmup.shutdown_guard();
        let shutdown = state.project.sdk_warmup.cancellation_token();
        let worker_shutdown = shutdown.clone();
        let cancellation = crate::cancel::CancelToken::new();
        let snapshot = state
            .project
            .host
            .snapshot()
            .with_cancellation(cancellation.clone());
        let cell = snapshot.member_candidate_cell();
        let revision = snapshot.revision;
        let current = Arc::clone(&state.project.current_revision);
        let (entered, entry) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        let (exited, exit) = crossbeam_channel::bounded(1);
        let (done, completion) = crossbeam_channel::bounded(1);
        state.project.preparation.candidate_attempt = Some(revision);
        state.project.preparation.candidates = Some(CandidatePreparation {
            completion,
            terminal: std::cell::Cell::new(None),
            cancellation: cancellation.clone(),
            deadline: u64::MAX,
            autonomous: true,
        });
        pool.spawn(
            JobClass::Background,
            move || {
                let checks = std::cell::Cell::new(0);
                let usable = snapshot
                    .member_candidate_cell()
                    .prepare_generation(&snapshot, || {
                        let check = checks.get();
                        checks.set(check + 1);
                        if check == 2 {
                            entered.send(()).unwrap();
                            gate.recv_timeout(MESSAGE_WAIT).unwrap();
                        }
                        !worker_shutdown.is_cancelled()
                            && current.load(Ordering::Acquire) == revision
                    });
                let _ = done.send(if usable {
                    CandidateSettlement::Prepared
                } else {
                    CandidateSettlement::CancelledOrStale
                });
                exited.send(usable).unwrap();
            },
            || {},
        )
        .unwrap();
        entry
            .recv_timeout(MESSAGE_WAIT)
            .expect("one candidate file was prepared");
        let active = cell.stats();
        assert_eq!(
            active.maintenance_files_relexed, 0,
            "the pass records completed work when it exits"
        );
        assert!(active.in_flight_bytes > 0);
        assert!(active.pinned_text_bytes > 0);
        assert_eq!(active.resident_bytes, 0);
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(1871, &uri, position)
        ));
        drop(guard);
        assert!(shutdown.is_cancelled());
        state.abandon_deferred(&server);
        let response = receive_response(&client, 1871);
        assert_eq!(
            response.response_result.unwrap_err().code,
            ErrorCode::RequestFailed as i32
        );
        assert!(cancellation.is_cancelled());
        release.send(()).unwrap();
        assert!(
            !exit
                .recv_timeout(MESSAGE_WAIT)
                .expect("cancelled candidate worker exited")
        );
        drop(pool);
        let stopped = cell.stats();
        assert_eq!(stopped.first_preparations, 1);
        assert_eq!(stopped.maintenance_files_relexed, 1);
        assert_eq!(stopped.in_flight_bytes, 0);
        assert_eq!(stopped.pinned_text_bytes, 0);
        assert_eq!(stopped.resident_bytes, 0);
        assert_eq!(stopped.resident_files, 0);
        assert!(state.project.preparation.candidates.is_none());
        assert!(state.project.preparation.deferred.is_empty());
        assert!(
            state
                .project
                .host
                .snapshot()
                .member_candidate_paths("sampleKey")
                .is_none()
        );
        assert!(
            client.receiver.try_recv().is_err(),
            "shutdown sends one terminal response"
        );
    }

    #[test]
    fn an_evicted_candidate_job_releases_the_exact_member_oracle_without_retry() {
        let project = member_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let (uri, position, expected) = member_references(&state, project.path());
        let cancels = Cancellation::new();
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 2,
            background: 1,
            background_quota: 3,
        });
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let (entered, entry) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || {
                entered.send(()).unwrap();
                gate.recv_timeout(MESSAGE_WAIT).unwrap();
            },
            || {},
        )
        .unwrap();
        entry.recv_timeout(MESSAGE_WAIT).unwrap();
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(1861, &uri, position)
        ));
        pool.spawn(JobClass::Background, || {}, || {}).unwrap();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        assert_eq!(
            state.project.preparation.candidate_outcome,
            Some(CandidateSettlement::Evicted)
        );
        release.send(()).unwrap();
        assert_eq!(
            receive_response(&client, 1861).response_result.unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        let stats = state.project.host.snapshot().member_candidate_stats();
        assert_eq!(stats.first_preparations, 0);
        assert!(stats.conservative_fallbacks > 0);
        assert!(state.project.preparation.deferred.is_empty());
    }

    fn member_fixture_project() -> tempfile::TempDir {
        let project = posting_fixture_project();
        let root = project.path().join("entry/src/main/ets");
        std::fs::write(
            root.join("lib.ets"),
            "export class Box { static readonly sampleKey: string = 'x'; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pages/Index.ets"),
            "import { Box } from '../lib';\nexport const first = Box.sampleKey;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("second.ets"),
            "import { Box } from './lib';\nexport const second = Box.sampleKey;\n",
        )
        .unwrap();
        project
    }

    fn member_references(
        state: &ServerState,
        project: &Path,
    ) -> (
        lsp_types::Uri,
        lsp_types::Position,
        Vec<lsp_types::Location>,
    ) {
        let declaration = project.join("entry/src/main/ets/lib.ets");
        let text = std::fs::read_to_string(&declaration).unwrap();
        let uri = crate::text::path_to_uri(&declaration);
        let position = arkts_lsp_test_support::coords::position_of(&text, "sampleKey", 0);
        let snapshot = state.project.host.snapshot();
        let expected = crate::features::references::references(&snapshot, &uri, position, true);
        snapshot
            .member_candidate_cell()
            .clear_member_references_for_test();
        assert_eq!(
            expected.len(),
            3,
            "the exact fallback oracle is declaration plus two uses"
        );
        (uri.parse().unwrap(), position, expected)
    }

    /// The diagnostics fixture, copied, with an import clause for a references
    /// request to anchor on: the posting holds that clause token.
    fn posting_fixture_project() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        copy_fixture_project(temp.path());
        let source_root = temp.path().join("entry/src/main/ets");
        std::fs::write(
            source_root.join("lib.ets"),
            "export function pick(value: number): string {\n  return String(value);\n}\n",
        )
        .expect("write the imported module");
        std::fs::write(
            source_root.join("pages/Index.ets"),
            "import { pick } from '../lib';\nexport const answer = pick(1);\n",
        )
        .expect("write the importing page");
        temp
    }

    /// The live clause position and answer for the posting fixture: the import's
    /// `pick` token, and the complete enumeration the posting must equal.
    fn live_references(
        state: &ServerState,
        project: &Path,
    ) -> (
        lsp_types::Uri,
        lsp_types::Position,
        Vec<lsp_types::Location>,
    ) {
        let page = project.join("entry/src/main/ets/pages/Index.ets");
        let text = std::fs::read_to_string(&page).expect("read the fixture page");
        let uri: lsp_types::Uri = crate::text::path_to_uri(&page).parse().expect("page uri");
        let position = arkts_lsp_test_support::coords::position_of(&text, "pick", 0);
        let live = crate::features::references::references(
            &state.project.host.snapshot(),
            &crate::text::path_to_uri(&page),
            position,
            true,
        );
        assert!(!live.is_empty(), "the fixture anchor names a declaration");
        (uri, position, live)
    }

    fn references_request(id: i32, uri: &lsp_types::Uri, position: lsp_types::Position) -> Request {
        Request::new(
            RequestId::from(id),
            "textDocument/references".to_string(),
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            },
        )
    }

    /// The lookups the slot's published posting has served.
    fn posting_lookups(state: &ServerState) -> usize {
        state
            .project
            .posting_slot
            .lock()
            .expect("the slot lock")
            .as_ref()
            .expect("the publication published a posting")
            .posting()
            .lookups()
    }

    /// One publication, one posting: the slot holds a generation paired with the
    /// **captured snapshot revision**, and publishing it reads no identity.
    #[test]
    fn a_published_generation_publishes_a_posting_at_the_captured_revision() {
        let (_temp, _server, _client, state) = indexed_session(&fixture_project());
        let snapshot = state.project.host.snapshot();
        let held = state
            .project
            .posting_slot
            .lock()
            .expect("the slot lock")
            .clone()
            .expect("the publication published a posting");
        assert_eq!(
            held.revision(),
            snapshot.revision,
            "the posting is paired with the revision it was derived from"
        );
        assert!(
            held.posting().is_complete(),
            "the fixture's project table is whole, so its posting is complete"
        );
        assert_eq!(
            held.posting().lookups(),
            0,
            "publishing the slot reads no identity"
        );
    }

    /// The end-to-end half found missing: a **real session's** posting,
    /// published by `refresh_persistent_index`, answered through the **real
    /// request table** must equal the posting-less live enumeration byte for
    /// byte — and the lookups counter must prove the posting was really read.
    ///
    /// Only one of the two assertions is worth anything: `lookups() > 0` alone
    /// stays green when the posting answers wrong, and equality alone stays
    /// green when the consumer silently ignored the posting.
    #[test]
    fn references_answered_from_a_published_posting_equal_the_live_answer() {
        let project = posting_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let (uri, position, live) = live_references(&state, project.path());
        let live_value = serde_json::to_value(&live).expect("serialize the live answer");
        let handlers = handler_table_with_posting(
            lsp_types::MarkupKind::Markdown,
            CheckProfile::Full,
            Arc::clone(&state.project.posting_slot),
        );
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        state.prepare_member_candidates(&pool, true);
        settle(&mut state, &server, &cancels, &pool, &handlers);

        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(730, &uri, position),
        );
        assert!(
            !deferred,
            "a proved table with prepared candidates answers directly"
        );
        let first = receive_response(&client, 730);
        let first_value = first.response_result.expect("the posted references answer");
        assert_eq!(
            first_value, live_value,
            "the posting path's answer must be the live enumeration byte for byte"
        );
        let first_answer: Vec<lsp_types::Location> =
            serde_json::from_value(first_value).expect("the answer is a location list");
        assert_eq!(first_answer, live, "and the same locations after decoding");
        let after_first = posting_lookups(&state);
        assert!(
            after_first > 0,
            "the request path really consulted the posting"
        );
        let cache_hits = state
            .project
            .host
            .snapshot()
            .member_candidate_stats()
            .member_reference_cache_hits;

        // A second request over the same generation reuses the complete answer
        // without reading or rebuilding the posting.
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(731, &uri, position),
        );
        assert!(!deferred, "the second reference is answered directly too");
        let second = receive_response(&client, 731);
        assert_eq!(
            second
                .response_result
                .expect("the second posted references answer"),
            live_value,
            "the second request answers the same live enumeration"
        );
        assert_eq!(
            posting_lookups(&state),
            after_first,
            "the exact reference cache avoids a second posting lookup"
        );
        assert!(
            state
                .project
                .host
                .snapshot()
                .member_candidate_stats()
                .member_reference_cache_hits
                > cache_hits,
            "the second request is answered by the exact reference cache"
        );
    }

    /// The guard is what refuses another generation, not the feature: the same
    /// snapshot's complete posting paired with `revision + 1` is never read, and
    /// the answer is the live enumeration.
    #[test]
    fn a_posting_of_another_revision_is_not_consumed_by_references() {
        let project = posting_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let (uri, position, live) = live_references(&state, project.path());
        let live_value = serde_json::to_value(&live).expect("serialize the live answer");
        let snapshot = state.project.host.snapshot();
        let moving = Arc::new(
            crate::index::persistent::SurfaceIndex::build(&snapshot)
                .index
                .occurrence_posting(),
        );
        assert!(
            moving.is_complete(),
            "the mismatched posting is complete, so only the revision guard can refuse it"
        );
        *state.project.posting_slot.lock().expect("the slot lock") =
            Some(crate::index::persistent_host::PostingSnapshot::new(
                Arc::clone(&moving),
                snapshot.revision + 1,
            ));

        let handlers = handler_table_with_posting(
            lsp_types::MarkupKind::Markdown,
            CheckProfile::Full,
            Arc::clone(&state.project.posting_slot),
        );
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        state.prepare_member_candidates(&pool, true);
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(732, &uri, position),
        );
        assert!(!deferred, "the reference is answered directly");
        let answer = receive_response(&client, 732);
        assert_eq!(
            answer
                .response_result
                .expect("the references answer despite the mismatch"),
            live_value,
            "a revision mismatch falls back to the live enumeration"
        );
        assert_eq!(
            moving.lookups(),
            0,
            "the guard refused the posting before the feature read an entry"
        );
    }

    /// end to end: a `didOpen` moves the revision while the index
    /// observation stays at the publication's revision. The request path must
    /// reuse the generation through the overlay-adjusted view — the same rows
    /// minus the opened file, which is read live — and answer the live
    /// enumeration byte for byte. Without the adjusted view the posting is
    /// refused and the request silently falls back; the lookups counter is what
    /// proves it did not.
    #[test]
    fn references_after_a_did_open_reuse_the_posting_across_the_revision_bump() {
        let project = posting_fixture_project();
        let (_temp, server, client, mut state) = indexed_session(project.path());
        let page = project.path().join("entry/src/main/ets/pages/Index.ets");
        let text = std::fs::read_to_string(&page).expect("read the fixture page");
        let uri: lsp_types::Uri = crate::text::path_to_uri(&page).parse().expect("page uri");
        let position = arkts_lsp_test_support::coords::position_of(&text, "pick", 0);

        // The editor opens the file it is about to query: one overlay move the
        // observer never sees (there is no publication), so the held posting is
        // one revision behind the captured snapshot.
        let document = Document::from_path(crate::text::path_to_uri(&page), &page, 1, &text);
        state.project.host.open(document);
        state.publish_input_commit(&server, RefreshSource::DocumentEdit);
        let snapshot = state.project.host.snapshot();
        let held = state
            .project
            .posting_slot
            .lock()
            .expect("the slot lock")
            .clone()
            .expect("the publication published a posting");
        assert_ne!(
            held.revision(),
            snapshot.revision,
            "the didOpen is the revision move this test is about"
        );
        let view = held
            .adjusted_for(&snapshot)
            .expect("the open is provable from the move record");
        assert!(
            view.is_adjusted(),
            "the request must answer from the overlay-adjusted view"
        );
        let lookups_before = view.lookups();

        let live = crate::features::references::references(
            &snapshot,
            &crate::text::path_to_uri(&page),
            position,
            true,
        );
        let live_value = serde_json::to_value(&live).expect("serialize the live answer");
        let handlers = handler_table_with_posting(
            lsp_types::MarkupKind::Markdown,
            CheckProfile::Full,
            Arc::clone(&state.project.posting_slot),
        );
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        state.prepare_member_candidates(&pool, true);
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(733, &uri, position),
        );
        assert!(!deferred, "the reference is answered directly");
        let answer = receive_response(&client, 733);
        assert_eq!(
            answer
                .response_result
                .expect("the references answer after the open"),
            live_value,
            "the adjusted view answers the live enumeration byte for byte"
        );
        assert!(
            posting_lookups(&state) > lookups_before,
            "the request really consulted the adjusted posting"
        );
    }

    fn request<T: serde::Serialize>(id: i32, method: &str, params: T) -> Message {
        Message::Request(Request::new(
            RequestId::from(id),
            method.to_string(),
            params,
        ))
    }

    fn notify<T: serde::Serialize>(method: &str, params: T) -> Message {
        Message::Notification(lsp_server::Notification::new(method.to_string(), params))
    }

    /// Start a session over an in-memory connection; returns the temp dir that
    /// owns its SDK and cache roots, the client end, and the server thread.
    fn start_session() -> (
        tempfile::TempDir,
        Connection,
        JoinHandle<anyhow::Result<()>>,
    ) {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, client) = Connection::memory();
        let handle =
            std::thread::spawn(move || crate::server::run_connection(server.into_raw(), config));
        (temp, client, handle)
    }

    /// the honest half: a session that attached a project says
    /// nothing about a **detached file service** — it resolved a project, so the
    /// message that explains a detached service is not its to send.
    ///
    /// This fixture's SDK root does not exist, so the one thing the handshake
    /// does say is that the session indexed no SDK package.
    /// That is a different fact from the resolution, and this pins both halves:
    /// the notice arrives, and it is not the detached one.
    ///
    /// The wait is bounded and the answer has already been sent by the time
    /// [`initialize_handshake`] returns, so the channel is conclusive rather
    /// than raced: whatever the handshake was going to say is queued before the
    /// helper can return.
    #[test]
    fn an_attached_session_announces_only_its_missing_sdk_context() {
        let (_temp, connection, handle) = start_session();
        initialize_handshake(&connection);
        let notice = next_log_message_containing(&connection, "indexed no SDK package");
        assert!(
            !notice.contains("as a detached file service"),
            "the session attached a project: {notice}"
        );

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut notices = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(message) = connection.receiver.recv_timeout(remaining) else {
                break;
            };
            if let Some(notice) = decode_log_message(&message) {
                notices.push(notice);
            }
        }
        assert!(
            notices
                .iter()
                .all(|notice| !notice.contains("as a detached file service")),
            "the attached session never announces a detached file service: {notices:?}"
        );
        assert!(
            notices
                .iter()
                .all(|notice| !notice.contains("indexed no SDK package")),
            "the missing SDK context is announced once: {notices:?}"
        );
        assert!(
            notice.contains("indexed no SDK package"),
            "the attached fixture announces the SDK context it never read: \
             {notice}"
        );
        shutdown(&connection, handle);
    }

    /// The initialize/initialized handshake, consuming nothing the server says
    /// about its resolution.
    fn initialize_handshake(connection: &Connection) {
        let params = lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: crate::text::path_to_uri(&fixture_project())
                    .parse()
                    .expect("workspace uri"),
                name: "fixture".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        };
        connection
            .sender
            .send(request(1, "initialize", params))
            .expect("send initialize");
        assert!(
            receive_response(connection, 1).response_result.is_ok(),
            "the session starts"
        );
        connection
            .sender
            .send(notify("initialized", lsp_types::InitializedParams {}))
            .expect("send initialized");
    }

    /// The initialize/initialized handshake, then the fixture document opened:
    /// the state every capability test below starts from.
    fn initialize(connection: &Connection) {
        initialize_handshake(connection);
        // The fixture workspace resolves **attached**, but its SDK root does not
        // exist, so the session's one handshake notice is that it indexed no SDK
        // package — the attached session's own
        // degradation, never the detached resolution notice. It is consumed here
        // so every test below reads exactly the traces it causes itself;
        // `an_attached_session_announces_only_its_missing_sdk_context` pins the
        // notice itself.
        let notice = next_log_message(connection);
        assert!(
            notice.contains("indexed no SDK package"),
            "the attached fixture announces its missing SDK context: {notice}"
        );
        connection
            .sender
            .send(notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: document_uri(),
                        language_id: "arkts".to_string(),
                        version: 1,
                        text: std::fs::read_to_string(fixture_document()).expect("fixture text"),
                    },
                },
            ))
            .expect("send didOpen");
    }

    fn document_uri() -> lsp_types::Uri {
        crate::text::path_to_uri(&fixture_document())
            .parse()
            .expect("document uri")
    }

    /// The response to `id`, ignoring everything else on the wire.
    fn receive_response(connection: &Connection, id: i32) -> Response {
        receive_response_with_traces(connection, id).0
    }

    /// The response to `id`, plus every `window/logMessage` the server sent
    /// while it was being produced.
    ///
    /// The traces are part of what these tests assert — a containment the client
    /// cannot see is a silence — so they are collected rather than dropped, and a
    /// response that arrives with none is a real outcome, not a missing message.
    fn receive_response_with_traces(connection: &Connection, id: i32) -> (Response, Vec<String>) {
        let mut traces = Vec::new();
        loop {
            let message = connection
                .receiver
                .recv_timeout(MESSAGE_WAIT)
                .unwrap_or_else(|error| {
                    panic!("no message arrived for request {id} within {MESSAGE_WAIT:?}: {error}")
                });
            if let Some(trace) = decode_log_message(&message) {
                traces.push(trace);
                continue;
            }
            if let Message::Response(response) = message
                && response.id == RequestId::from(id)
            {
                return (response, traces);
            }
        }
    }

    /// The `window/logMessage` in `message`, if it is one.
    fn decode_log_message(message: &Message) -> Option<String> {
        let Message::Notification(notification) = message else {
            return None;
        };
        if notification.method != LOG_MESSAGE_METHOD {
            return None;
        }
        let params: lsp_types::LogMessageParams =
            serde_json::from_value(notification.params.clone()).ok()?;
        Some(params.message)
    }

    /// Arm the boundary's next injected failure and wait for the acknowledgement.
    fn arm_fault(connection: &Connection, id: i32, class: &str, stage: &str, repeat: u32) {
        arm_fault_with(
            connection,
            id,
            class,
            stage,
            "the injected state-owner failure",
            repeat,
        );
    }

    /// [`arm_fault`] with the panic's own message, so a test can find the trace
    /// this fault produced among the session's other log lines.
    fn arm_fault_with(
        connection: &Connection,
        id: i32,
        class: &str,
        stage: &str,
        message: &str,
        repeat: u32,
    ) {
        connection
            .sender
            .send(request(
                id,
                ARM_FAULT_METHOD,
                serde_json::json!({
                    "class": class,
                    "stage": stage,
                    "message": message,
                    "repeat": repeat,
                }),
            ))
            .expect("send the arming request");
        let (response, _) = receive_response_with_traces(connection, id);
        assert!(
            response.response_result.is_ok(),
            "the arming request is acknowledged, so the fault cannot race the message that \
             trips it: {response:?}"
        );
    }

    /// Arm a torn publication inside the host: the next host mutation runs, and
    /// then unwinds before its commit is recorded.
    fn arm_torn_publication(connection: &Connection, id: i32) {
        connection
            .sender
            .send(request(
                id,
                TORN_PUBLICATION_METHOD,
                serde_json::Value::Null,
            ))
            .expect("send the torn-publication request");
        assert!(receive_response(connection, id).response_result.is_ok());
    }

    /// Assert the client observed a containment trace for `class`, that it
    /// carried no panic payload, and that it names what the session did next.
    fn assert_containment_trace(traces: &[String], class: &str, recovery: &str) {
        let found = traces
            .iter()
            .find(|trace| trace.contains("contained a state-owner panic"));
        let trace =
            found.unwrap_or_else(|| panic!("a containment trace for {class}; got {traces:?}"));
        assert!(
            trace.contains(class),
            "the trace names the step that failed: {trace}"
        );
        assert!(
            trace.contains(recovery),
            "the trace says what the session did about it: {trace}"
        );
        assert!(
            trace.contains("panic detail was written to the server's stderr"),
            "the trace says where the redacted payload went: {trace}"
        );
        assert!(
            !trace.contains("the injected state-owner failure")
                && !trace.contains("injected failure inside the publication step"),
            "the panic payload stays out of the client trace: {trace}"
        );
        assert!(
            !trace.contains(env!("CARGO_MANIFEST_DIR")),
            "the trace carries no server source path: {trace}"
        );
    }

    /// Whether a response for `id` arrives within [`SILENCE_WAIT`].
    ///
    /// A failure detector, not a synchronisation delay: a live session answers as
    /// soon as it has an answer, and the only thing being measured here is the
    /// absence of one.
    fn answered_within(connection: &Connection, id: i32) -> bool {
        let deadline = std::time::Instant::now() + SILENCE_WAIT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match connection.receiver.recv_timeout(left) {
                Ok(Message::Response(response)) if response.id == RequestId::from(id) => {
                    return true;
                }
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    }

    /// One pooled capability a panicking request cannot be confused with: the
    /// fixture's diagnostics, answered from the pool.
    fn document_diagnostic(id: i32) -> Message {
        request(
            id,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: document_uri(),
                },
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        )
    }

    fn shutdown(connection: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
        connection
            .sender
            .send(request(90, "shutdown", serde_json::Value::Null))
            .expect("send shutdown");
        assert!(receive_response(connection, 90).response_result.is_ok());
        connection
            .sender
            .send(notify("exit", serde_json::Value::Null))
            .expect("send exit");
        handle
            .join()
            .expect("server thread")
            .expect("clean exit: no panic ended the session");
    }

    /// A panicking request is answered with an internal error, and the pool
    /// keeps every worker it was built with.
    ///
    /// One panicking request per worker is sent — the count that would walk the
    /// pool down to zero, one lost worker at a time — and then a real
    /// pooled capability has to be answered and the session has to shut down
    /// cleanly. Mutation evidence: with the containment removed, the first
    /// panicking request is never answered and this test fails at that wait
    /// (and the pool loses a worker with it).
    #[test]
    fn a_panicking_request_is_answered_and_leaves_the_pool_intact() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        let panics = pool_workers();
        for offset in 0..panics {
            let id = 10 + offset as i32;
            connection
                .sender
                .send(request(id, PANIC_METHOD, "panic from the test"))
                .expect("send panicking request");
            let response = receive_response(&connection, id);
            let error = response
                .response_result
                .expect_err("a panicking request is answered with an error");
            assert_eq!(
                error.code,
                ErrorCode::InternalError as i32,
                "internal failures are internal errors: {error:?}"
            );
            assert!(
                error.message.contains("panic from the test"),
                "the panic's own message reaches the client: {error:?}"
            );
            assert!(
                !error.message.contains(env!("CARGO_MANIFEST_DIR")),
                "the response carries no server source path: {error:?}"
            );
        }

        // Every worker has now served a request that panicked. The pool must
        // still answer a capability, and the session must still end cleanly.
        connection
            .sender
            .send(document_diagnostic(100))
            .expect("send diagnostic");
        let response = receive_response(&connection, 100);
        assert!(
            response.response_result.is_ok(),
            "the pool answers after {panics} panicking requests: {response:?}"
        );
        shutdown(&connection, handle);
    }

    /// A panic in an **Inline** capability is answered with an internal error
    /// and the session keeps serving (W20).
    ///
    /// `documentSymbol`/`foldingRange` are advertised and synchronous, so they
    /// were the one advertised request path with no container: a panic there
    /// answered nothing and ended the session. Mutation evidence:
    /// removing the `contained_response` wrapper makes this test fail at the
    /// response wait (and the `Inline` panic ends the session).
    #[test]
    fn a_panicking_inline_request_is_answered_and_leaves_the_session_intact() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        connection
            .sender
            .send(request(
                10,
                PANIC_INLINE_METHOD,
                "inline panic from the test",
            ))
            .expect("send the panicking inline request");
        let response = receive_response(&connection, 10);
        let error = response
            .response_result
            .expect_err("a panicking inline request is answered with an error");
        assert_eq!(
            error.code,
            ErrorCode::InternalError as i32,
            "internal failures are internal errors: {error:?}"
        );
        assert!(
            error.message.contains("inline panic from the test"),
            "the panic's own message reaches the client: {error:?}"
        );
        assert!(
            !error.message.contains(env!("CARGO_MANIFEST_DIR")),
            "the response carries no server source path: {error:?}"
        );

        // The session still answers a pooled capability and ends cleanly.
        connection
            .sender
            .send(document_diagnostic(11))
            .expect("send diagnostic");
        assert!(
            receive_response(&connection, 11).response_result.is_ok(),
            "the session answers after an inline panic"
        );
        shutdown(&connection, handle);
    }

    /// A panic on the **state owner before the host was touched** is contained:
    /// the session records it and keeps serving, and the next request is answered
    /// normally.
    ///
    /// This is the case the old bound got wrong in the other direction. It ended
    /// the whole session over a defect in one message, which cost every other
    /// document its service — and the host it was protecting was untouched,
    /// because the panic happened before any publication transaction started. The
    /// decision is now made on the host's own commit record, not on "the state
    /// owner panicked, so it must be torn".
    ///
    /// Mutation evidence: without the boundary the unwinding frame crosses `run`
    /// and the thread dies (`handle.join()` is `Err`), and with the boundary
    /// answering nothing this test would wait for a response that never comes.
    /// Arm a real CPU spin on the next matching state-owner step (test seam).
    fn arm_slow_fault(connection: &Connection, id: i32, class: &str, delay_millis: u64) {
        connection
            .sender
            .send(request(
                id,
                ARM_FAULT_METHOD,
                serde_json::json!({
                    "class": class,
                    "stage": "before",
                    "delayMillis": delay_millis,
                }),
            ))
            .expect("send the slow-fault arming request");
        let response = receive_response(connection, id);
        assert!(
            response.response_result.is_ok(),
            "the slow fault is acknowledged: {response:?}"
        );
    }

    /// Read the production stall detector's counters (test-only request).
    fn state_owner_stalls(connection: &Connection, id: i32) -> (u64, u64) {
        connection
            .sender
            .send(request(
                id,
                TEST_STATE_OWNER_STALLS_METHOD,
                serde_json::Value::Null,
            ))
            .expect("send the stall-counter request");
        let value = receive_response(connection, id)
            .response_result
            .expect("the stall counters answer");
        (
            value["stalls"].as_u64().expect("a stall count"),
            value["maxMicros"].as_u64().expect("a max stall"),
        )
    }

    /// The **production** state-owner watchdog turns red for a real long
    /// computation injected inside the real dispatch boundary, and stays green
    /// for ordinary requests.
    /// The production meter is visible through `arkts/runtimeStats` without a
    /// trace: a completed request is counted, and cancellation/error classes
    /// stay separate.
    #[test]
    fn runtime_stats_reports_production_outcome_counts() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);
        connection
            .sender
            .send(document_diagnostic(80))
            .expect("send a diagnostic request");
        assert!(
            receive_response(&connection, 80).response_result.is_ok(),
            "the diagnostic request is answered"
        );
        connection
            .sender
            .send(request(
                81,
                RUNTIME_STATS_METHOD,
                serde_json::json!({"level": "basic"}),
            ))
            .expect("send runtimeStats");
        let value = receive_response(&connection, 81)
            .response_result
            .expect("runtimeStats answers");
        assert_eq!(
            value["memoryBudget"]["totalBytes"],
            serde_json::json!(crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES)
        );
        assert!(
            value["memoryBudget"]["resident"]["parseCacheBytes"].is_u64(),
            "the configured envelope carries a resident reading: {value:#?}"
        );
        assert_eq!(
            value["memoryBudget"]["partitioning"]["sumEqualsTotal"],
            serde_json::json!(true)
        );
        assert_eq!(
            value["memoryBudget"]["residentAccounting"]["additive"],
            serde_json::json!(false)
        );
        assert_eq!(
            value["memoryBudget"]["residentAccounting"]["partitionViolations"],
            serde_json::json!([])
        );
        assert_eq!(
            value["memoryBudget"]["residentAccounting"]["hardCap"]["includesRss"],
            serde_json::json!(false)
        );
        assert_eq!(value["memoryBudget"]["sessionCount"], serde_json::json!(1));
        assert_eq!(
            value["memoryBudget"]["privateInputsPerSessionBytes"],
            value["memoryBudget"]["partitions"]["privateInputsBytes"]
        );
        for field in [
            "budgetBytes",
            "firstPreparations",
            "queryTextBytes",
            "queryLexBytes",
            "budgetFallbacks",
            "incompleteTables",
            "residentBytes",
            "pinnedTextBytes",
            "inFlightBytes",
            "preparationPeakBytes",
            "spellingCacheBytes",
        ] {
            assert!(
                value["memoryBudget"]["memberCandidates"][field].is_u64(),
                "member-candidate {field} is a measured count: {value:#?}"
            );
        }
        for group in [
            "documentation",
            "ambientSpelling",
            "memberReferenceCache",
            "intrinsicReferenceCache",
        ] {
            assert!(
                value["memoryBudget"]["memberCandidates"][group].is_object(),
                "member-candidate {group} exposes its deterministic counters: {value:#?}"
            );
        }
        for field in [
            "entries",
            "residentBytes",
            "evictions",
            "rejectedAdmissions",
        ] {
            assert!(
                value["memoryBudget"]["memberCandidates"]["memberReferenceCache"][field].is_u64(),
                "exact-reference-cache {field} is a measured count: {value:#?}"
            );
        }
        let rows = value["request_outcomes"]
            .as_array()
            .expect("the document carries request_outcomes");
        let diagnostic = rows
            .iter()
            .find(|row| row["method"] == "textDocument/diagnostic")
            .unwrap_or_else(|| panic!("a diagnostic outcome row: {rows:#?}"));
        assert!(
            diagnostic["complete"].as_u64().unwrap_or(0) >= 1,
            "the answered request is counted complete: {diagnostic}"
        );
        assert_eq!(diagnostic["cancelled"], serde_json::json!(0));
        assert_eq!(diagnostic["errors"], serde_json::json!(0));
        shutdown(&connection, handle);
    }

    /// The real `workspace/symbol` entry: a client partial token produces
    /// `$/progress` chunks and exactly one terminal response (
    #[test]
    fn a_workspace_symbol_partial_token_streams_progress_and_one_response() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);
        connection
            .sender
            .send(request(
                70,
                "workspace/symbol",
                serde_json::json!({"query": "", "partialResultToken": "partial"}),
            ))
            .expect("send workspace/symbol with a partial token");

        let mut chunks = 0usize;
        loop {
            let message = connection
                .receiver
                .recv_timeout(MESSAGE_WAIT)
                .expect("the workspace/symbol session answers");
            match message {
                Message::Notification(notification) if notification.method == "$/progress" => {
                    assert_eq!(
                        notification.params["token"],
                        serde_json::json!("partial"),
                        "the chunk carries the client's partial token"
                    );
                    assert!(
                        notification.params["value"].is_array(),
                        "a partial chunk is an array of symbols: {notification:?}"
                    );
                    chunks += 1;
                }
                Message::Response(response) if response.id == RequestId::from(70) => {
                    assert_eq!(
                        response
                            .response_result
                            .expect("a successful terminal response"),
                        serde_json::Value::Null,
                        "a partial-token request ends with a null terminal result"
                    );
                    break;
                }
                Message::Response(other) => {
                    panic!("unexpected terminal response for {}", other.id)
                }
                _ => {}
            }
        }
        assert!(chunks >= 1, "at least one real partial chunk arrived");
        assert!(
            !answered_within(&connection, 70),
            "the request has exactly one terminal response, not a second one"
        );
        shutdown(&connection, handle);
    }

    /// The session prepares the `workspace/symbol` catalog off the request path
    /// the first publication starts one background build, and
    /// the request reads that generation without adding a second build.
    #[test]
    fn the_publication_prepares_the_workspace_symbol_catalog_for_requests() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);
        let report = wait_for_symbol_catalog_prewarm(&connection);
        let ready_revision = report["ready"]["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("the publication prepared the catalog: {report}"));
        assert!(
            report["completed"].as_u64().unwrap_or(0) >= 1,
            "the background job settled and the loop observed it: {report}"
        );
        let builds = report["catalogBuilds"]
            .as_u64()
            .unwrap_or_else(|| panic!("the preparation built the catalog: {report}"));
        assert!(builds >= 1, "{report}");

        connection
            .sender
            .send(request(
                70,
                "workspace/symbol",
                serde_json::json!({"query": ""}),
            ))
            .expect("send workspace/symbol");
        let symbols = receive_response(&connection, 70)
            .response_result
            .expect("the prepared catalog answers");
        let symbols = symbols.as_array().expect("a symbol array");
        assert!(
            !symbols.is_empty(),
            "the fixture's module-level declarations are found: {symbols:?}"
        );
        for symbol in symbols {
            assert_eq!(
                symbol["data"]["revision"], ready_revision,
                "the answer is the prepared generation: {symbol}"
            );
        }

        let after = wait_for_symbol_catalog_prewarm(&connection);
        assert_eq!(
            after["catalogBuilds"].as_u64(),
            Some(builds),
            "the request read the prepared generation instead of building: {after}"
        );
        let counters = &after["catalogCounters"];
        assert_eq!(counters["builds"].as_u64(), Some(builds), "{after}");
        assert!(
            counters["cacheHits"].as_u64().unwrap_or(0) >= 1,
            "the request reused the prepared generation: {after}"
        );
        assert!(
            counters["filesScanned"].as_u64().unwrap_or(0) > 0,
            "the cold preparation accounted its file scan: {after}"
        );
        assert!(
            counters["residentBytes"].as_u64().unwrap_or(0) > 0,
            "the installed catalog accounted its payload: {after}"
        );
        shutdown(&connection, handle);
    }

    /// A publication only *queues* the catalog preparation: with the pool's
    /// only worker held, the terminal build step returns, no catalog build has
    /// run, and releasing the worker lets the queued preparation install the
    /// generation.
    #[test]
    fn a_publication_queues_the_catalog_preparation_and_never_builds_it_on_the_state_owner() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        // One worker, held: the preparation is queued but cannot run, so the
        // state owner's publication step is observable in isolation.
        let pool = Arc::new(TaskPool::new(1));
        state.pool = Some(Arc::clone(&pool));
        let (release, gate) = crossbeam_channel::bounded(1);
        pool.spawn(
            JobClass::Background,
            move || {
                let _ = gate.recv();
            },
            || {},
        )
        .expect("the blocker is queued");

        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert_eq!(
            state.project.symbol_prewarm.started, 1,
            "the terminal publication queues exactly one preparation"
        );
        assert_eq!(
            state.project.host.snapshot().symbol_catalog_builds(),
            0,
            "the state owner never builds the catalog"
        );
        assert!(
            state
                .project
                .host
                .snapshot()
                .symbol_catalog_if_ready()
                .is_none(),
            "the queued job has not run yet"
        );

        release.send(()).expect("release the worker");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pool) = state.pool.clone() {
                state.project.start_symbol_catalog_prewarm(&pool);
            }
            if state
                .project
                .host
                .snapshot()
                .symbol_catalog_if_ready()
                .is_some()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the queued preparation installs its generation"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            state.project.symbol_prewarm.completed >= 1,
            "the loop observes the settled job"
        );
        assert_eq!(
            state.project.host.snapshot().symbol_catalog_builds(),
            1,
            "exactly one background build ran"
        );
    }

    /// Poll the session's catalog-preparation observation until the background
    /// job settled, bounded so a broken wiring fails instead of hanging.
    fn wait_for_symbol_catalog_prewarm(connection: &Connection) -> serde_json::Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut id = 900;
        loop {
            connection
                .sender
                .send(request(
                    id,
                    TEST_SYMBOL_PREWARM_METHOD,
                    serde_json::Value::Null,
                ))
                .expect("send the catalog-preparation observation");
            let value = receive_response(connection, id)
                .response_result
                .expect("the catalog-preparation observation answers");
            if value["ready"].is_object() && value["completed"].as_u64().unwrap_or(0) >= 1 {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the publication never prepared the catalog: {value}"
            );
            id += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_long_state_owner_step_is_detected_by_the_production_watchdog() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        arm_slow_fault(&connection, 40, "request", 400);
        connection
            .sender
            .send(document_diagnostic(41))
            .expect("send the delayed request");
        let (response, traces) = receive_response_with_traces(&connection, 41);
        assert!(
            response.response_result.is_ok(),
            "the delayed request still gets its one answer"
        );
        assert!(
            traces
                .iter()
                .any(|trace| trace.contains("state-owner stall")),
            "the production detector reports the stall where a client can see it: {traces:?}"
        );
        let (stalls, max_us) = state_owner_stalls(&connection, 42);
        assert!(stalls >= 1, "the watchdog counted the injected long step");
        assert!(
            max_us >= 400_000,
            "the watchdog measured the real 400ms computation: {max_us} us"
        );

        // Negative control: the same detector is not simply always red. Three
        // ordinary requests afterwards add no stall.
        for id in 43..=45 {
            connection
                .sender
                .send(document_diagnostic(id))
                .expect("send an ordinary request");
            assert!(
                receive_response(&connection, id).response_result.is_ok(),
                "the ordinary request is answered"
            );
        }
        let (stalls_after, _) = state_owner_stalls(&connection, 46);
        assert_eq!(
            stalls_after, stalls,
            "ordinary requests do not trip the state-owner watchdog"
        );

        shutdown(&connection, handle);
    }

    #[test]
    fn a_state_owner_panic_before_the_host_is_touched_is_contained_and_serving_continues() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        connection
            .sender
            .send(notify(PANIC_NOTIFICATION_METHOD, serde_json::Value::Null))
            .expect("send the panicking notification");
        let trace = next_log_message_containing(&connection, "contained a state-owner panic");
        assert_containment_trace(
            std::slice::from_ref(&trace),
            "a notification",
            "keeps serving",
        );

        // The session is still a session: a pooled capability is answered, and
        // shutdown/exit still work.
        connection
            .sender
            .send(document_diagnostic(100))
            .expect("send diagnostic");
        assert!(
            receive_response(&connection, 100).response_result.is_ok(),
            "the next request is answered after a contained notification panic"
        );
        shutdown(&connection, handle);
    }

    /// A panic on the state owner **before a request was dispatched** is
    /// contained, and the request that caused it is answered with an internal
    /// error rather than left waiting forever.
    ///
    /// The claim is what makes this one answer: the loop registers the request
    /// before dispatching it, and the boundary may answer only while no handler
    /// has taken the answer over. A handler that had taken it — a worker that
    /// will answer, or an answer already sent — is left alone, so the same
    /// boundary cannot produce two responses for one id.
    #[test]
    fn a_contained_request_panic_answers_the_client_and_leaves_the_session_serving() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        arm_fault(&connection, 20, "request", "before", 1);
        connection
            .sender
            .send(document_diagnostic(21))
            .expect("send the request the boundary is about to fail");
        let (response, traces) = receive_response_with_traces(&connection, 21);

        let error = response
            .response_result
            .expect_err("the failed request is answered, not left waiting");
        assert_eq!(
            error.code,
            ErrorCode::InternalError as i32,
            "a panic is an internal error: {error:?}"
        );
        assert!(
            error.message.contains("the injected state-owner failure"),
            "the panic's own bounded message reaches the client: {error:?}"
        );
        assert_containment_trace(&traces, "a request", "keeps serving");

        // Exactly one response for that id, and the session still serves.
        assert!(
            !answered_within(&connection, 21),
            "the failed request is answered once, not twice"
        );
        connection
            .sender
            .send(document_diagnostic(22))
            .expect("send the next request");
        assert!(
            receive_response(&connection, 22).response_result.is_ok(),
            "the request after a contained panic is answered normally"
        );
        shutdown(&connection, handle);
    }

    /// A panic inside a **watcher batch** is contained, and the events the batch
    /// carried are not lost with it.
    ///
    /// The policy hands a released batch over: it is out of the pending set from
    /// that moment until the host publishes it, so a step that unwound in between
    /// would otherwise drop the client's observations without a word. The
    /// boundary hands them back, and says so in the same bounded trace.
    #[test]
    fn a_contained_watcher_batch_returns_its_events_and_the_session_keeps_serving() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        // Two distinct paths, so the batch is a real one and the requeue is a
        // real return of more than one event.
        arm_fault(&connection, 30, "watcherBatch", "during", 1);
        connection
            .sender
            .send(notify(
                "workspace/didChangeWatchedFiles",
                lsp_types::DidChangeWatchedFilesParams {
                    changes: vec![
                        lsp_types::FileEvent {
                            uri: crate::text::path_to_uri(&fixture_document())
                                .parse()
                                .expect("file uri"),
                            typ: lsp_types::FileChangeType::CHANGED,
                        },
                        lsp_types::FileEvent {
                            uri: crate::text::path_to_uri(
                                &fixture_project().join("oh-package.json5"),
                            )
                            .parse()
                            .expect("file uri"),
                            typ: lsp_types::FileChangeType::CHANGED,
                        },
                    ],
                },
            ))
            .expect("send the watched-files notification");

        // The batch is applied under a hard-cap flush so it leaves the pending
        // set inside the same step; the policy below is the production one, so the
        // test drives a barrier flush to release the rest.
        let mut trace = next_log_message(&connection);
        for _ in 0..8 {
            if trace.contains("contained a state-owner panic") {
                break;
            }
            trace = next_log_message(&connection);
        }
        assert_containment_trace(
            std::slice::from_ref(&trace),
            "a watched-file batch",
            "keeps serving",
        );
        assert!(
            trace.contains("went back to the pending set unobserved"),
            "the trace says every released event went back unobserved, which is what the requeue \
             does and a silent drop would not: {trace}"
        );

        connection
            .sender
            .send(document_diagnostic(31))
            .expect("send the next request");
        assert!(
            receive_response(&connection, 31).response_result.is_ok(),
            "the session serves after a contained watcher batch"
        );
        shutdown(&connection, handle);
    }

    /// A panic inside `arkts/reloadProject` is contained, the request is
    /// answered, and the session keeps serving.
    ///
    /// The reload is the one request that publishes the *whole* project on the
    /// state owner, so it is the request class's real test of the boundary: the
    /// answer and the consistency decision have to come out of one place.
    #[test]
    fn a_contained_reload_panic_answers_the_client_and_leaves_the_session_serving() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        arm_fault(&connection, 40, "reload", "during", 1);
        connection
            .sender
            .send(request(41, RELOAD_PROJECT_METHOD, serde_json::Value::Null))
            .expect("send the reload");
        let (response, traces) = receive_response_with_traces(&connection, 41);
        let error = response
            .response_result
            .expect_err("the failed reload is answered, not left waiting");
        assert_eq!(error.code, ErrorCode::InternalError as i32, "{error:?}");
        assert!(
            error.message.contains("the injected state-owner failure"),
            "the panic's own bounded message reaches the client: {error:?}"
        );
        assert_containment_trace(&traces, "an explicit project reload", "keeps serving");

        connection
            .sender
            .send(document_diagnostic(42))
            .expect("send the next request");
        assert!(
            receive_response(&connection, 42).response_result.is_ok(),
            "the session serves after a contained reload panic"
        );
        shutdown(&connection, handle);
    }

    /// A panic **inside a publication transaction** does not publish half a state:
    /// the session ends instead, because the host's own commit record says the
    /// transaction did not commit.
    ///
    /// This is the decision the whole design turns on. A message-class boundary
    /// alone would contain this panic and keep serving — from a host whose inputs
    /// were half written. The evidence is `PublicationState::Torn`, which
    /// `analysis::host` reports because its publication step began and did not
    /// return; no caller infers consistency from how far the step probably got.
    ///
    /// Mutation evidence: contain this panic as if the host were committed and
    /// the next request would be answered from torn inputs — which is exactly
    /// what the assertion that no response ever arrives forbids.
    #[test]
    fn a_panic_inside_a_publication_transaction_ends_the_session_without_publishing() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        // The next host mutation — a `didChange` on the open document — runs its
        // publication step and unwinds before committing it.
        arm_torn_publication(&connection, 50);
        connection
            .sender
            .send(notify(
                "textDocument/didChange",
                lsp_types::DidChangeTextDocumentParams {
                    text_document: lsp_types::VersionedTextDocumentIdentifier {
                        uri: document_uri(),
                        version: 2,
                    },
                    content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: "// a change the host cannot commit\n".to_string(),
                    }],
                },
            ))
            .expect("send the didChange that tears the host");
        // A request the torn host must never answer.
        connection
            .sender
            .send(document_diagnostic(51))
            .expect("send a request that must never be answered");

        let trace = next_log_message(&connection);
        assert_containment_trace(
            std::slice::from_ref(&trace),
            "a notification",
            "this session ends rather than answering from state it cannot account for",
        );

        let error = handle
            .join()
            .expect("the session returns an error instead of unwinding out of `run`")
            .expect_err("an unprovable state ends the session rather than serving on");
        assert!(
            error
                .to_string()
                .contains("publication transaction was in flight"),
            "the session's error names the evidence it acted on: {error}"
        );
        assert!(
            !answered_within(&connection, 51),
            "no request is answered from a host whose transaction never committed"
        );
    }

    /// A **run** of consecutive state-owner panics is bounded: the session
    /// contains them up to [`MAX_CONTAINED_STATE_PANICS`] and then stops, rather
    /// than failing every message forever.
    ///
    /// Containment is right for a recoverable defect and wrong as a way to live:
    /// a message class that panics on every message would otherwise be contained
    /// forever, each containment costing the client a failed request while the
    /// loop kept taking work it will also fail. The counter resets on the first
    /// step that returns, so a session that recovers pays nothing.
    #[test]
    fn a_run_of_consecutive_state_owner_panics_stops_at_the_budget() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        // Armed in one request because the counter resets on every step that
        // returns — and an arming request between the panics would break the run.
        arm_fault(
            &connection,
            60,
            "notification",
            "before",
            MAX_CONTAINED_STATE_PANICS + 1,
        );
        for _ in 0..MAX_CONTAINED_STATE_PANICS {
            connection
                .sender
                .send(notify("initialized", serde_json::Value::Null))
                .expect("send a notification the boundary will fail");
            let trace = next_log_message(&connection);
            assert!(
                trace.contains("keeps serving"),
                "each panic inside the budget is contained: {trace}"
            );
            assert!(
                trace.contains(&format!(
                    "consecutive contained panic {} of {MAX_CONTAINED_STATE_PANICS}",
                    trace
                        .split("consecutive contained panic ")
                        .nth(1)
                        .and_then(|rest| rest.split(' ').next())
                        .unwrap_or_default()
                )),
                "the trace counts the run: {trace}"
            );
        }
        // The next one is past the budget.
        connection
            .sender
            .send(notify("initialized", serde_json::Value::Null))
            .expect("send the notification that exhausts the budget");
        let trace = next_log_message(&connection);
        assert!(
            trace.contains("stops containing them"),
            "the run's end is reported, not just counted: {trace}"
        );

        let error = handle
            .join()
            .expect("the session returns an error instead of unwinding")
            .expect_err("an exhausted budget ends the session");
        assert!(
            error.to_string().contains("consecutive state-owner panics"),
            "the session's error names the exhausted budget: {error}"
        );
    }

    /// A contained panic leaves **no** bookkeeping behind: the failed request's
    /// cancellation entry is gone, the session's watcher queue is whole, and no
    /// progress token is left open.
    ///
    /// The observable is the property `Cancellation` documents for its own sake:
    /// only an *active* request id is tracked, so a late `$/cancelRequest` for an
    /// id whose entry is gone cannot poison the next request that reuses that id.
    /// A leaked entry would make a fresh request answer `RequestCanceled` for a
    /// cancellation the client sent to a request that had already failed.
    #[test]
    fn a_contained_panic_leaves_no_pending_request_cancellation_or_progress_token() {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);

        // The failed request reuses the id a later request will take, so a leaked
        // entry would be observable.
        arm_fault(&connection, 70, "request", "before", 1);
        connection
            .sender
            .send(document_diagnostic(71))
            .expect("send the request the boundary will fail");
        assert!(
            receive_response(&connection, 71).response_result.is_err(),
            "the request failed"
        );
        connection
            .sender
            .send(notify("$/cancelRequest", serde_json::json!({ "id": 71 })))
            .expect("send the late cancellation");
        connection
            .sender
            .send(document_diagnostic(71))
            .expect("reuse the id");
        let response = receive_response(&connection, 71);
        assert!(
            response.response_result.is_ok(),
            "the failed request left no cancellation entry behind: {response:?}"
        );

        shutdown(&connection, handle);
    }

    /// A work-done token is **ended exactly once**, on every path a pull can
    /// leave by — completed, cancelled, and abandoned mid-stream.
    ///
    /// LSP 3.17 requires the `Begin`/`Report`/`End` stream to be balanced, and a
    /// token left open is a progress indicator the client can never dismiss. The
    /// request layer contained a panic in the pull for as long as there was a
    /// container for one, and the report's own closing `End` never ran: the
    /// stream's owner now closes it, so the end is a property of the owner
    /// rather than of each exit remembering.
    #[test]
    fn a_work_done_token_is_ended_exactly_once_on_every_path() {
        let (connection, client) = Connection::memory();
        let token = lsp_types::ProgressToken::String("wd-1".to_string());

        // Abandoned mid-stream: the pull's `Begin` went out and nothing closed
        // it, so the sink's own drop is the only thing left to do it.
        let abandoned = WorkspaceProgressSink {
            sender: connection.sender.clone(),
            work_done: Some(token.clone()),
            partial: None,
            work_done_ended: false,
        };
        abandoned.work_done(lsp_types::WorkDoneProgress::Begin(
            lsp_types::WorkDoneProgressBegin {
                title: "ArkTS workspace diagnostics".to_string(),
                cancellable: Some(true),
                message: None,
                percentage: Some(0),
            },
        ));
        assert_eq!(progress_messages(&client).len(), 1, "only the Begin so far");
        drop(abandoned);
        let messages = progress_messages(&client);
        assert_eq!(
            work_done_ends(&messages),
            1,
            "a stream the pull never closed is closed once, on the way out: {messages:?}"
        );

        // Completed: the report closes it, and the drop must not close it again.
        let mut completed = WorkspaceProgressSink {
            sender: connection.sender.clone(),
            work_done: Some(token.clone()),
            partial: None,
            work_done_ended: false,
        };
        completed.end_work_done("workspace diagnostics: complete".to_string());
        drop(completed);
        assert_eq!(
            work_done_ends(&progress_messages(&client)),
            1,
            "a stream the pull closed is not closed a second time"
        );
    }

    /// Every `$/progress` notification the client received and not yet read.
    fn progress_messages(client: &Connection) -> Vec<serde_json::Value> {
        let mut messages = Vec::new();
        while let Ok(message) = client.receiver.try_recv() {
            if let Message::Notification(notification) = message
                && notification.method == PROGRESS_METHOD
            {
                messages.push(notification.params);
            }
        }
        messages
    }

    /// How many of `messages` are a work-done `End`.
    fn work_done_ends(messages: &[serde_json::Value]) -> usize {
        messages
            .iter()
            .filter(|params| {
                params
                    .get("value")
                    .and_then(|value| value.get("kind"))
                    .and_then(serde_json::Value::as_str)
                    == Some("end")
            })
            .count()
    }

    /// A request the pool cannot take is answered, not turned into a session
    /// error: the client is waiting on an answer either way.
    ///
    /// The pool is built in the state it reaches only when every worker has
    /// exited (`TaskPool::disconnected`), because containment is what keeps a
    /// live pool's workers alive.
    #[test]
    fn an_unschedulable_request_is_answered_instead_of_ending_the_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            // The test drives one handler directly; a client with no dynamic
            // watched-file capability sends no registration.
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        // The request must reach the pool, not defer on a preparation: drive
        // the initialize preload to its terminal step first, so the gate finds
        // a complete table and answers `Ready`.
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(
            state.project.host.project_inputs_complete(),
            "the fixture's preload proves the table, so the request needs no preparation"
        );
        let pool = TaskPool::disconnected();
        let cancels = Cancellation::new();
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let handler = handlers
            .into_iter()
            .find(|handler| handler.method() == "textDocument/definition")
            .expect("the definition capability is in the table");
        let mut claim = Some(AnswerClaim::new(&cancels, &RequestId::from(5)));
        let mut ctx = RequestContext {
            connection: &server,
            state: &mut state,
            cancels: &cancels,
            pool: &pool,
            claim: &mut claim,
        };
        let request = Request::new(
            RequestId::from(5),
            "textDocument/definition".to_string(),
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: document_uri(),
                    },
                    position: lsp_types::Position {
                        line: 0,
                        character: 6,
                    },
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        );

        let exit = handler
            .handle(&mut ctx, request)
            .expect("an unschedulable request is not a session error");
        assert!(!exit, "the session keeps running");
        let response = client
            .receiver
            .recv_timeout(MESSAGE_WAIT)
            .expect("the unschedulable request is answered");
        let Message::Response(response) = response else {
            panic!("expected a response, got {response:?}");
        };
        assert_eq!(response.id, RequestId::from(5));
        let error = response
            .response_result
            .expect_err("an unschedulable request is answered with an error");
        assert_eq!(error.code, ErrorCode::InternalError as i32);
        assert!(
            error.message.contains("no worker"),
            "the answer says why the request could not be scheduled: {error:?}"
        );
    }

    /// The next `window/logMessage` handed to the client, decoded.
    fn next_log_message(connection: &Connection) -> String {
        let message = connection
            .receiver
            .recv_timeout(MESSAGE_WAIT)
            .expect("a trace is sent as a protocol message");
        let Message::Notification(notification) = message else {
            panic!("expected a notification, got {message:?}");
        };
        assert_eq!(notification.method, LOG_MESSAGE_METHOD);
        let params: lsp_types::LogMessageParams =
            serde_json::from_value(notification.params).expect("logMessage params");
        assert_eq!(params.typ, lsp_types::MessageType::WARNING);
        params.message
    }

    /// The next `window/logMessage` containing `needle`.
    ///
    /// Background preparation may legitimately report another warning before
    /// the event under test. This preserves a bounded wait for the exact trace
    /// being asserted without depending on that independent ordering.
    fn next_log_message_containing(connection: &Connection, needle: &str) -> String {
        let deadline = Instant::now() + MESSAGE_WAIT;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("a matching trace arrives within MESSAGE_WAIT");
            let message = connection
                .receiver
                .recv_timeout(remaining)
                .expect("a matching trace is sent before the bounded deadline");
            if let Some(trace) = decode_log_message(&message)
                && trace.contains(needle)
            {
                return trace;
            }
        }
    }

    /// A trace is bounded in **characters**, and a truncated one says so and
    /// says how much was left out — so a reader can tell a short message from a
    /// cut one, and a client never has to receive an unbounded
    /// `window/logMessage`.
    ///
    /// The reproduction this pins: a trace echoes
    /// client-derived text (a URI here; an import-specifier path in the load-gap
    /// trace below), and the per-file cap allows 64 MiB of it, so before the
    /// bound one message could grow to the size of its source.
    #[test]
    fn a_trace_is_bounded_and_marks_what_was_elided() {
        let (server, client) = Connection::memory();
        let policy = TracePolicy::new(server.sender.raw().clone());

        let short = "refused textDocument/didChange for file:///a.ets at version 2";
        trace(&policy, short.to_string());
        assert_eq!(
            next_log_message(&client),
            short,
            "a trace within the bound is passed through unchanged"
        );

        let huge = "x".repeat(TRACE_CHARACTER_LIMIT * 4 + 7);
        let message = format!("refused textDocument/didOpen for {huge}");
        trace(&policy, message);
        let bounded = next_log_message(&client);
        assert_eq!(
            bounded.chars().count(),
            TRACE_CHARACTER_LIMIT,
            "the wire line is hard-bounded at the character limit, marker included"
        );
        assert!(bounded.contains("more characters, truncated]"), "{bounded}");
        assert!(
            bounded.starts_with("refused textDocument/didOpen for xxx"),
            "the start of the trace — the method, the document, the reason — survives: {bounded}"
        );
        assert!(
            bounded.ends_with("more characters, truncated]"),
            "the elided count is reported so a reader knows what is missing: {bounded}"
        );
        assert!(
            bounded.len() < 2 * TRACE_CHARACTER_LIMIT,
            "the whole message is a log line, not the client's text back: {} bytes",
            bounded.len()
        );
    }

    /// The load-gap trace keeps **every** named failure visible when one of
    /// them is enormous: the per-item bound cuts the name, not the others, and
    /// the whole message stays within the message limit.
    #[test]
    fn a_load_gap_trace_names_path_categories_not_paths() {
        let (server, client) = Connection::memory();
        // A failure path the way the loader builds one: a directory joined with
        // an import specifier from a source file — 5000 bytes here, and a file
        // within the 64 MiB cap can carry one ~64 MiB long.
        let huge = PathBuf::from(format!("/p/src/{}", "A".repeat(5000)));
        let report = LoadReport {
            files: 0,
            dirs: 0,
            provider_files: 3,
            provider_dirs: 0,
            provider_dir_pages: 0,
            surface_seeds: 0,
            rounds: 0,
            truncated: false,
            removed: Vec::new(),
            ambient_incomplete: false,
            ambient_unmatched: Vec::new(),
            dynamic_import_incomplete: false,
            failures: vec![
                (
                    huge.clone(),
                    crate::base_db::InputError::unreadable(huge, "the file could not be read"),
                ),
                (
                    PathBuf::from("/outside/private.ets"),
                    crate::base_db::InputError::not_found(PathBuf::from("/outside/private.ets")),
                ),
                (
                    PathBuf::from("/p/src/second.ets"),
                    crate::base_db::InputError::oversized(PathBuf::from("/p/src/second.ets"), 1),
                ),
                (
                    PathBuf::from("/p/src/third.ets"),
                    crate::base_db::InputError::not_found(PathBuf::from("/p/src/third.ets")),
                ),
            ],
        };
        trace_load_gaps(
            &TracePolicy::new(server.sender.raw().clone()),
            "the project preload",
            Path::new("/p"),
            &report,
        );
        let message = next_log_message(&client);

        assert!(
            message.contains("4 path(s) could not be read"),
            "the count is of failed paths, not of characters: {message}"
        );
        assert!(
            message.contains("a project file"),
            "a project failure is named as a path category: {message}"
        );
        assert!(
            message.contains("a path outside the project"),
            "an outside path is named as a category: {message}"
        );
        assert!(
            !message.contains("src/")
                && !message.contains("AAA")
                && !message.contains("second.ets"),
            "the trace names no relative path or file name: {message}"
        );
        assert!(
            !message.contains("/p/") && !message.contains("/outside/"),
            "the trace carries no absolute project or outside path: {message}"
        );
        assert!(
            message.chars().count() <= TRACE_CHARACTER_LIMIT,
            "the message stays within the hard message limit: {} characters",
            message.chars().count()
        );
    }

    /// A watcher notification's non-`file:` URIs are dropped with a trace, and
    /// the ones that name a workspace path survive in client order.
    ///
    /// This is the mapping the batcher consumes; the batcher's own merge,
    /// deadline, cap and degradation rules are pinned by the unit tests beside
    /// it (`src/server/watcher.rs`), with an injected fake clock.
    #[test]
    fn a_watcher_notification_keeps_file_uris_and_traces_the_drops() {
        let (server, client) = Connection::memory();
        let notification = lsp_server::Notification::new(
            "workspace/didChangeWatchedFiles".to_string(),
            lsp_types::DidChangeWatchedFilesParams {
                changes: vec![
                    lsp_types::FileEvent {
                        uri: "file:///p/a.ets".parse().expect("uri"),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                    lsp_types::FileEvent {
                        uri: "untitled:Untitled-1".parse().expect("uri"),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                ],
            },
        );
        let policy = TracePolicy::new(server.sender.raw().clone());
        let changes = watched_notification_changes(&policy, &notification);
        assert_eq!(
            changes,
            vec![WatchedChange::new(
                "/p/a.ets",
                crate::analysis::host::WatchedChangeKind::Changed
            )],
            "the non-file URI names no workspace path"
        );
        assert!(
            matches!(
                client.receiver.try_recv(),
                Ok(Message::Notification(log))
                    if log.method == LOG_MESSAGE_METHOD
            ),
            "the drop is traced, not silent"
        );
    }

    /// Every advertised request capability is handled, and every handled
    /// request method is advertised.
    ///
    /// The two tables are hand-maintained (`capabilities()` builds the
    /// `ServerCapabilities`; `handler_table()` lists the handlers), and the
    /// audit's §7.1 marked the missing cross-check as the reason "adding an
    /// LSP request capability" was 3 unguarded edits: a capability added
    /// without a handler advertises a method the server answers with
    /// `MethodNotFound`, and a handler added without a capability is dead
    /// code no client can reach. This test makes either one a failure.
    ///
    /// The advertised side is **structural**, not a hand-written list of the
    /// fields the server happens to set: `capabilities::advertised_request_methods`
    /// destructures `ServerCapabilities` with every field named and no `..`
    /// (the struct is not `#[non_exhaustive]` in `lsp-types` 0.97), so a field
    /// added to the struct is a compile error there until it is mapped either
    /// to the method it advertises or to the unadvertised assertion. That
    /// closes the advertised direction the first version left open: a
    /// capability such as `type_definition_provider`, set with no
    /// `textDocument/typeDefinition` handler, reddens the
    /// `advertised_but_unsupported` assertion instead of passing silently (the
    /// review's RV1, `4bb8abc`).
    ///
    /// `textDocument/didOpen`/`didChange`/`didClose`/`didSave` and the
    /// watched-files notification are **not** in the table: they are
    /// notifications (no id, no response), so the sync capability's
    /// advertisement is asserted separately rather than mapped to a method.
    ///
    /// The catalog's `Supported` client-to-server requests are the third view of
    /// the same fact (`server::catalog`): they must name the same methods the
    /// handler table serves, so the coverage matrix cannot describe a capability
    /// the server does not have — or omit one it does.
    #[test]
    fn advertised_request_capabilities_are_exactly_the_handled_methods() {
        // The client opts into file operations, so the negotiated
        // `workspace/willRenameFiles` capability is part of the advertised
        // set this symmetry check compares with the handler table.
        let client = lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                    will_rename: Some(true),
                    ..lsp_types::WorkspaceFileOperationsClientCapabilities::default()
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        };
        let advertised =
            capabilities::advertised_request_methods(capabilities::capabilities(&client));
        let mut handled = handled_request_methods();
        handled.sort_unstable();
        assert_eq!(
            advertised, handled,
            "the advertised request capabilities and the handler table must be the same set"
        );

        // The catalog is the third view of the same fact: its `Supported`
        // client-to-server requests must be exactly the handler table's methods.
        let mut catalog_advertised = super::super::catalog::advertised_request_methods();
        catalog_advertised.sort_unstable();
        assert_eq!(
            catalog_advertised, handled,
            "the capability catalog's supported requests and the handler table must be the same set"
        );
    }
    /// A snapshot holding one configuration document, for the two executor
    /// guard tests below.
    fn config_snapshot() -> AnalysisSnapshot {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/guard/project"),
            workspace_uri: "file:///guard/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "guard".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::from_lsp(
            "file:///guard/project/build-profile.json5",
            "json5",
            1,
            "{ \"apiType\": \"stage\" }\n",
        ));
        host.snapshot()
    }

    /// The compute the two guard tests run: a trivial configuration answer.
    fn config_probe(_snapshot: &AnalysisSnapshot, _params: &()) -> u8 {
        0
    }

    /// A host with one open ArkTS document, for the semantic-tokens guard
    /// tests.
    fn semantic_tokens_host() -> AnalysisHost {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/guard/project"),
            workspace_uri: "file:///guard/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "guard".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::from_lsp(
            "file:///guard/project/entry/src/main/ets/Index.ets",
            "arkts",
            1,
            "const alpha = 1;\nconst beta = alpha;\n",
        ));
        host
    }

    fn semantic_tokens_snapshot() -> AnalysisSnapshot {
        semantic_tokens_host().snapshot()
    }

    fn semantic_tokens_params() -> lsp_types::SemanticTokensParams {
        lsp_types::SemanticTokensParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: "file:///guard/project/entry/src/main/ets/Index.ets"
                    .parse()
                    .expect("uri"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    /// The compute and commit the semantic-token guard tests drive: the same
    /// pair the handler table's full entry wires, so the guard ordering is
    /// measured through the production functions.
    fn semantic_tokens_compute(
        snapshot: &AnalysisSnapshot,
        params: &lsp_types::SemanticTokensParams,
    ) -> Result<Option<lsp_types::SemanticTokensResult>, RequestFailure> {
        Ok(crate::server::semantic_tokens::full_tokens(
            snapshot, params,
        ))
    }

    fn semantic_tokens_commit(
        cache: &Mutex<SemanticTokensCache>,
        snapshot: &AnalysisSnapshot,
        params: &lsp_types::SemanticTokensParams,
        result: &Option<lsp_types::SemanticTokensResult>,
    ) {
        if let Some(lsp_types::SemanticTokensResult::Tokens(tokens)) = result {
            crate::server::semantic_tokens::remember_answer(
                cache,
                snapshot,
                params.text_document.uri.as_str(),
                tokens,
            );
        }
    }

    /// A semantic-tokens answer whose snapshot moved under it is answered
    /// `ContentModified`, never presented as the current document's tokens —
    /// and the discarded answer never enters the delta cache.
    #[test]
    fn a_semantic_tokens_response_from_a_stale_snapshot_is_answered_content_modified() {
        // A real move, not just a revision bump: the document's own dependency
        // epoch moves, so the answer's read set is no longer provably current.
        let mut host = semantic_tokens_host();
        let snapshot = host.snapshot();
        let uri = "file:///guard/project/entry/src/main/ets/Index.ets";
        host.change(
            uri,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const gamma = 1;\nconst delta = gamma;\n".to_string(),
            }],
        )
        .expect("the guard document is open");
        let cancels = Cancellation::new();
        let id = RequestId::from("stale-semantic-tokens".to_string());
        let revision = AtomicU64::new(host.revision());
        let cache = Mutex::new(SemanticTokensCache::default());
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            semantic_tokens_params(),
            semantic_tokens_compute,
            |snapshot, params, result| semantic_tokens_commit(&cache, snapshot, params, result),
        );
        let error = response
            .response_result
            .expect_err("a stale answer is refused");
        assert_eq!(error.code, ErrorCode::ContentModified as i32, "{error:?}");
        assert_eq!(
            cache.lock().expect("the cache").len(),
            0,
            "a ContentModified answer is never committed as a delta base"
        );
    }

    /// The inlay-hint truncation notice is a **commit**: an answer the
    /// cancellation guard discards never tells the client it was truncated,
    /// and a sent answer reports it exactly once.
    #[test]
    fn the_inlay_hint_truncation_notice_is_a_commit() {
        use crate::features::inlay_hints::InlayHintAnswer;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let snapshot = semantic_tokens_snapshot();
        let revision = AtomicU64::new(snapshot.revision);
        let notices = Arc::new(AtomicUsize::new(0));

        // Cancelled while the worker computes: the pre-compute check passed, so
        // the post-compute one discards the answer and the commit never runs.
        let cancels = Cancellation::new();
        let id = RequestId::from("discarded-inlay-hints".to_string());
        cancels.start(&id);
        let compute_cancels = cancels.clone();
        let compute_id = id.clone();
        let counted = Arc::clone(&notices);
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            (),
            move |_snapshot, _params| {
                compute_cancels.cancel(&compute_id);
                Ok(InlayHintAnswer {
                    hints: Vec::new(),
                    truncated: true,
                })
            },
            move |_snapshot, _params, answer: &InlayHintAnswer| {
                if answer.truncated {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        let error = response
            .response_result
            .expect_err("a cancelled answer is discarded");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(
            notices.load(Ordering::SeqCst),
            0,
            "a discarded answer sends no truncation notice"
        );

        // The same answer, sent: the notice is committed once.
        let cancels = Cancellation::new();
        let id = RequestId::from("sent-inlay-hints".to_string());
        cancels.start(&id);
        let counted = Arc::clone(&notices);
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            (),
            |_snapshot, _params| {
                Ok(InlayHintAnswer {
                    hints: Vec::new(),
                    truncated: true,
                })
            },
            move |_snapshot, _params, answer: &InlayHintAnswer| {
                if answer.truncated {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        assert!(
            response.response_result.is_ok(),
            "the answer is sent: {response:?}"
        );
        assert_eq!(
            notices.load(Ordering::SeqCst),
            1,
            "the sent answer reports the truncation exactly once"
        );
    }

    /// A pre-cancelled semantic-tokens request is never computed, never
    /// committed: the client receives `RequestCanceled` and the cache stays
    /// empty.
    #[test]
    fn a_pre_cancelled_semantic_tokens_request_is_answered_request_canceled() {
        let snapshot = semantic_tokens_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("cancel-semantic-tokens".to_string());
        cancels.start(&id);
        cancels.cancel(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let cache = Mutex::new(SemanticTokensCache::default());
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            semantic_tokens_params(),
            semantic_tokens_compute,
            |snapshot, params, result| semantic_tokens_commit(&cache, snapshot, params, result),
        );
        let error = response
            .response_result
            .expect_err("a cancelled request is not computed");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(cache.lock().expect("the cache").len(), 0);
    }

    /// A cancellation that lands **after** the compute finished is answered
    /// `RequestCanceled`, and the computed answer is not committed: the client
    /// never received its id, so it must not become a base either.
    #[test]
    fn a_post_compute_cancelled_semantic_tokens_answer_is_not_committed() {
        let snapshot = semantic_tokens_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("post-cancel-semantic-tokens".to_string());
        cancels.start(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let cache = Mutex::new(SemanticTokensCache::default());
        let compute_cancels = cancels.clone();
        let compute_id = id.clone();
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            semantic_tokens_params(),
            |snapshot, params| {
                // The client's cancel arrives while the worker computes: the
                // pre-compute check already passed, the post-compute one must
                // discard this answer.
                compute_cancels.cancel(&compute_id);
                semantic_tokens_compute(snapshot, params)
            },
            |snapshot, params, result| semantic_tokens_commit(&cache, snapshot, params, result),
        );
        let error = response
            .response_result
            .expect_err("a cancelled answer is discarded");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(
            cache.lock().expect("the cache").len(),
            0,
            "a post-compute cancellation never commits a base"
        );
    }

    /// The positive half of the commit contract: an answer that passes both
    /// guards and is sent **is** retained, so the next delta has a base.
    #[test]
    fn an_answered_semantic_tokens_response_is_committed() {
        let snapshot = semantic_tokens_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("sent-semantic-tokens".to_string());
        cancels.start(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let cache = Mutex::new(SemanticTokensCache::default());
        let response = pooled_fallible_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            semantic_tokens_params(),
            semantic_tokens_compute,
            |snapshot, params, result| semantic_tokens_commit(&cache, snapshot, params, result),
        );
        assert!(
            response.response_result.is_ok(),
            "the answer is sent: {response:?}"
        );
        assert_eq!(
            cache.lock().expect("the cache").len(),
            1,
            "the sent answer is the next delta's base"
        );
    }

    /// A configuration request the client cancelled is answered
    /// `RequestCanceled`, never computed and never a panic.
    #[test]
    fn a_cancelled_config_request_is_answered_request_canceled() {
        let snapshot = config_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("cancel-config".to_string());
        cancels.start(&id);
        cancels.cancel(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let response = pooled_response(&snapshot, &revision, &cancels, id, (), config_probe);
        let error = response
            .response_result
            .expect_err("a cancelled request is not computed");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
    }

    /// A partial completeness with the given axes: `checked` of `planned`
    /// targets answered, with the SDK ambient surface whole or not.
    fn completeness(checked: usize, sdk_ambient_complete: bool) -> WorkspaceCompleteness {
        WorkspaceCompleteness {
            enumerated: 3,
            planned: 3,
            checked,
            unpublished: 0,
            plan_truncated: false,
            input_complete: true,
            sdk_ambient_complete,
            response_truncated: false,
        }
    }

    /// every non-stale pull records its own scope, whether or not
    /// the pull's completeness is announced, and the two numbers plus the flag
    /// are exactly what the runtime-statistics section reports.
    #[test]
    fn a_workspace_pull_records_the_scope_the_statistics_report() {
        let mut publication = WorkspacePublication::default();
        assert_eq!(
            publication.scope, None,
            "no pull has run, so there is no reading"
        );
        let truncated = WorkspaceCompleteness {
            enumerated: 6390,
            planned: 2048,
            checked: 2048,
            unpublished: 0,
            plan_truncated: true,
            input_complete: true,
            sdk_ambient_complete: true,
            response_truncated: false,
        };
        assert!(
            publication.should_publish(truncated, 7),
            "a truncated plan is a partial state and is announced"
        );
        assert_eq!(
            publication.scope,
            Some(WorkspaceDiagnosticReading {
                enumerated: 6390,
                planned: 2048,
                checked: 2048,
                truncated: true,
            }),
            "the enumeration, the plan's length and the flag reach the document"
        );

        // A whole pull announces nothing but still replaces the reading: the
        // statistics describe the last thing the session did.
        let whole = WorkspaceCompleteness {
            enumerated: 754,
            planned: 754,
            checked: 754,
            unpublished: 0,
            plan_truncated: false,
            input_complete: true,
            sdk_ambient_complete: true,
            response_truncated: false,
        };
        assert!(!publication.should_publish(whole, 8));
        assert_eq!(
            publication.scope,
            Some(WorkspaceDiagnosticReading {
                enumerated: 754,
                planned: 754,
                checked: 754,
                truncated: false,
            }),
            "754 files do not reach the bound, and the reading says so"
        );
    }

    /// a pull computed from an older revision is a stale answer and
    /// may not speak for the session — it neither announces nor rewrites the
    /// reported scope.
    #[test]
    fn a_stale_pull_never_rewrites_the_reported_scope() {
        let mut publication = WorkspacePublication::default();
        assert!(publication.should_publish(completeness(3, false), 9));
        let recorded = publication.scope;
        assert_eq!(
            recorded,
            Some(WorkspaceDiagnosticReading {
                enumerated: 3,
                planned: 3,
                checked: 3,
                truncated: false,
            })
        );
        assert!(!publication.should_publish(completeness(1, false), 8));
        assert_eq!(
            publication.scope, recorded,
            "a stale pull leaves the last good reading alone"
        );
    }

    #[test]
    fn a_repeated_partial_workspace_state_is_announced_exactly_once() {
        let mut publication = WorkspacePublication::default();
        let degraded = completeness(3, false);
        assert!(
            publication.should_publish(degraded, 7),
            "the first partial report is announced"
        );
        for revision in 7..12 {
            assert!(
                !publication.should_publish(degraded, revision),
                "an unchanged degraded state must not be repeated (revision {revision})"
            );
        }
    }

    #[test]
    fn a_changed_partial_axis_or_reason_is_announced_again() {
        let mut publication = WorkspacePublication::default();
        assert!(publication.should_publish(completeness(3, false), 7));
        assert!(
            !publication.should_publish(completeness(3, false), 8),
            "identical axes are silent"
        );
        assert!(
            publication.should_publish(completeness(2, false), 9),
            "fewer checked targets is a new fact"
        );
        assert!(
            publication.should_publish(completeness(2, true), 10),
            "a different reason is a new fact"
        );
    }

    #[test]
    fn recovery_clears_the_record_so_a_later_degradation_is_announced() {
        let mut publication = WorkspacePublication::default();
        let degraded = completeness(3, false);
        let whole = completeness(3, true);
        assert!(publication.should_publish(degraded, 7));
        assert!(!publication.should_publish(degraded, 8));
        assert!(
            !publication.should_publish(whole, 9),
            "a whole-project report is the normal answer, never announced"
        );
        assert!(
            publication.should_publish(degraded, 10),
            "degrading again after recovery must be announced"
        );
    }

    #[test]
    fn a_stale_workspace_pull_cannot_speak_for_the_session() {
        let mut publication = WorkspacePublication::default();
        let degraded = completeness(3, false);
        assert!(publication.should_publish(degraded, 12));
        assert!(
            !publication.should_publish(completeness(3, true), 11),
            "an older complete pull must not clear a newer record"
        );
        assert!(
            !publication.should_publish(degraded, 12),
            "the newer degraded state is still recorded"
        );
        assert!(
            publication.should_publish(completeness(2, false), 13),
            "a newer different state still announces"
        );
    }

    /// A `workspace/diagnostic` the client cancelled **before** its compute ran
    /// is answered `RequestCanceled` with no report and no partial-result
    /// chunk — the deterministic half of the cancellation contract (the
    /// mid-computation half is
    /// `features::diagnostics::tests::a_cancelled_workspace_pull_reports_cancellation_and_ends_progress`).
    #[test]
    fn a_pre_cancelled_workspace_pull_is_answered_request_canceled() {
        let snapshot = config_snapshot();
        let (connection, _client) = Connection::memory();
        let cancels = Cancellation::new();
        let id = RequestId::from("cancel-workspace".to_string());
        cancels.start(&id);
        cancels.cancel(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let params = lsp_types::WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: Vec::new(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: Some(lsp_types::NumberOrString::Number(1)),
            },
            partial_result_params: lsp_types::PartialResultParams {
                partial_result_token: Some(lsp_types::NumberOrString::Number(2)),
            },
        };
        let publication = Mutex::new(WorkspacePublication::default());
        let pull = WorkspacePull {
            snapshot: &snapshot,
            current_revision: &revision,
            cancels: &cancels,
            project_targets: &[],
            profile: CheckProfile::Full,
            id,
            params: &params,
            sender: &connection.sender,
            trace: None,
            publication: &publication,
        };
        let response = workspace_diagnostic_response(&pull);
        let error = response
            .response_result
            .expect_err("a cancelled pull is not computed");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert!(
            _client.receiver.try_recv().is_err(),
            "a cancelled pull streams no progress and no partial result"
        );
    }

    /// A configuration answer whose snapshot moved under it is answered
    /// `ContentModified`, never presented as the current document's answer.
    #[test]
    fn a_config_response_from_a_stale_snapshot_is_answered_content_modified() {
        let snapshot = config_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("stale-config".to_string());
        // The published revision moved after this snapshot was captured.
        let revision = AtomicU64::new(snapshot.revision + 1);
        let response = pooled_response(&snapshot, &revision, &cancels, id, (), config_probe);
        let error = response
            .response_result
            .expect_err("a stale answer is refused");
        assert_eq!(error.code, ErrorCode::ContentModified as i32, "{error:?}");
    }

    /// Formatting uses the pooled cancellation guard exactly like every other
    /// capability: a request cancelled before its compute runs is answered
    /// `RequestCanceled` and publishes no edit.
    #[test]
    fn a_pre_cancelled_formatting_request_is_answered_request_canceled() {
        let snapshot = config_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("cancel-format".to_string());
        cancels.start(&id);
        cancels.cancel(&id);
        let revision = AtomicU64::new(snapshot.revision);
        let params = lsp_types::DocumentFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: "file:///guard/project/build-profile.json5"
                    .parse()
                    .expect("uri"),
            },
            options: lsp_types::FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..lsp_types::FormattingOptions::default()
            },
            work_done_progress_params: Default::default(),
        };
        let response = pooled_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            params,
            |snapshot, params| crate::features::format::format_document(snapshot, params).edits,
        );
        let error = response
            .response_result
            .expect_err("a cancelled formatting request is not computed");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
    }

    /// A formatting answer whose snapshot moved under it is answered
    /// `ContentModified`, never presented as the current buffer's edits.
    #[test]
    fn a_formatting_response_from_a_stale_snapshot_is_answered_content_modified() {
        let snapshot = config_snapshot();
        let cancels = Cancellation::new();
        let id = RequestId::from("stale-format".to_string());
        let revision = AtomicU64::new(snapshot.revision + 1);
        let params = lsp_types::DocumentFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: "file:///guard/project/build-profile.json5"
                    .parse()
                    .expect("uri"),
            },
            options: lsp_types::FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..lsp_types::FormattingOptions::default()
            },
            work_done_progress_params: Default::default(),
        };
        let response = pooled_response(
            &snapshot,
            &revision,
            &cancels,
            id,
            params,
            |snapshot, params| crate::features::format::format_document(snapshot, params).edits,
        );
        let error = response
            .response_result
            .expect_err("a stale formatting answer is refused");
        assert_eq!(error.code, ErrorCode::ContentModified as i32, "{error:?}");
    }

    /// A request that arrives while a build is in flight **waits** for it: the
    /// state owner advances the build by a bounded number of steps before the
    /// capability runs, and the wait ends on the finished generation.
    ///
    /// The step budget is the tiny one a test can set
    /// ([`AnalysisHost::with_step_budget`]), so a small fixture builds across
    /// many steps exactly as a large project does at production defaults. With
    /// one step per request the first call cannot finish the build, which is
    /// what makes the bounded wait observable: it returns "still running" and
    /// the next call resumes it.
    #[test]
    fn a_request_waits_for_a_build_in_flight_by_advancing_it() {
        use crate::analysis::loader::BatchBudget;
        use crate::analysis::snapshot::LoadGeneration;

        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");

        // A one-read step budget and a one-step wait: every call is a bounded
        // wait that this fixture cannot satisfy in one step.
        state.project.host = state.project.host.with_step_budget(BatchBudget {
            files: 1,
            dirs: 1,
            bytes: 1,
        });
        state.build_steps_per_request = 1;
        state.project.host.begin_project_build();
        assert!(state.project.host.build_in_flight());
        assert!(
            state.advance_project_build(&server),
            "one bounded step cannot finish the build, so the wait reports it still running"
        );
        // A build the bounded wait did not finish is refused, not answered
        // partially: the refusal carries the `Building` reason.
        let mid = whole_project_refusal(&state.project.host.snapshot())
            .expect("a build still running after the bounded wait is refused");
        assert_eq!(mid.code as i32, ErrorCode::RequestFailed as i32);
        assert!(
            mid.message.contains("still being built"),
            "the refusal names the in-flight build: {}",
            mid.message
        );

        let mut steps = 1usize;
        while state.advance_project_build(&server) {
            steps += 1;
            assert!(steps < 1_000, "the bounded wait must make progress");
        }
        assert!(
            steps > 1,
            "the build took more than the first request's bounded wait"
        );
        assert_eq!(
            state.project.host.load_generation(),
            LoadGeneration::Ready,
            "the wait ends on the finished generation, never on a partial one"
        );
        assert!(!state.project.host.build_in_flight());

        // A host that never attempted a load is not refused: the new states are
        // the only ones that change an answer.
        let untouched = AnalysisHost::new(
            Arc::new(crate::project::model::ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/untouched/generation"),
                workspace_uri: "file:///untouched/generation".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: Default::default(),
                issues: Vec::new(),
                config_digest: "untouched".to_string(),
            }),
            Arc::new(crate::resolution::sdk::SdkModel::empty()),
        );
        assert_eq!(untouched.load_generation(), LoadGeneration::NotAttempted);
        assert!(
            whole_project_refusal(&untouched.snapshot()).is_none(),
            "a host that never preloaded answers whole-project questions the pre- way"
        );
    }

    /// The rediscovery a reload starts moves the client-visible revision with
    /// it, before the build finishes.
    ///
    /// `set_project_and_sdk` is snapshot-visible state, so the host revision
    /// moves the moment the plan is replaced. If the server's published revision
    /// waited for the terminal step instead, every pooled request in the reload
    /// window would compare a new snapshot against the old published revision
    /// and be refused `ContentModified` — false (the document did not change)
    /// and fatal for capabilities the client cannot retry.
    #[test]
    fn a_started_reload_publishes_the_revision_it_moved() {
        use crate::analysis::loader::BatchBudget;

        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path().join("project");
        copy_fixture_project(&project);
        let config = ServerConfig::new(
            project.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_step_budget(
            BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            },
            1,
        );
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");

        let before = state.project.host.revision();
        // The rediscovery must be a real change for the assertion below: a
        // trailing newline moves the project's manifest digest, and the model
        // identity with it. An unchanged rediscovery no longer moves anything
        // which is why this test changes the fixture first.
        let manifest = project.join("entry/src/main/module.json5");
        let text = std::fs::read_to_string(&manifest).expect("the module manifest");
        std::fs::write(&manifest, format!("{text}\n")).expect("rewrite the module manifest");
        state.observe_reload(&server);
        state.reload_project(&server).expect("the fixture reloads");
        assert!(
            state.project.host.build_in_flight(),
            "a one-step bound cannot finish the reload's build"
        );
        assert!(
            state.project.host.revision() != before,
            "the rediscovery moves the host revision"
        );
        assert_eq!(
            state.project.current_revision.load(Ordering::Acquire),
            state.project.host.revision(),
            "the client-visible revision moves with the rediscovery, not at the terminal step"
        );
    }

    /// The reload handler's ownership check resolves `..` and symlinked
    /// spellings the way the broker's owner resolver does: a URI inside the
    /// project is accepted, and one that escapes it is not.
    #[test]
    fn a_reload_uri_must_stay_inside_the_project() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        let page = root.join("entry/src/main/ets/page.ets");
        std::fs::create_dir_all(page.parent().expect("page parent")).expect("fixture dirs");
        std::fs::write(&page, "export const page = 1;\n").expect("fixture page");

        assert!(uri_is_within_project(
            &crate::text::path_to_uri(&page),
            &root
        ));
        assert!(
            !uri_is_within_project(
                &crate::text::path_to_uri(&root.join("entry/../../elsewhere.ets")),
                &root
            ),
            "a URI must not escape the project through `..`"
        );
        assert!(!uri_is_within_project("untitled:page", &root));
    }

    /// Cancelling the answer releases only the response slot: the build's
    /// terminal publication still takes the build-publication refresh path and
    /// still withdraws the degraded watcher fact.
    #[test]
    fn a_cancelled_reload_still_publishes_the_build_commit_and_recovers() {
        use crate::analysis::loader::BatchBudget;

        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path().join("project");
        copy_fixture_project(&project);
        let config = ServerConfig::new(
            project.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_step_budget(
            BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            },
            1,
        );
        let (server, _client) = Connection::memory();
        // The refresh request this test asserts on is only sent to a client
        // that advertised support.
        let capabilities = lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                diagnostic: Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                    refresh_support: Some(true),
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        };
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&capabilities),
            &capabilities,
        )
        .expect("the fixture project loads");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }

        // Degrade the project the way the policy's transition does, and publish
        // that revision without asking for a refresh: this test owns the
        // terminal side effects, not the degradation's own request.
        state.project.host.mark_watcher_degraded();
        state.publish_revision();

        // A source change is first read by the build, so the terminal
        // publication is the reload's one effective input commit.
        let page = project.join("entry/src/main/ets/pages/Index.ets");
        let text = std::fs::read_to_string(&page).expect("fixture page");
        std::fs::write(&page, format!("{text}\n// reload build marker\n")).expect("rewrite page");

        state.observe_reload(&server);
        state.reload_project(&server).expect("the fixture reloads");
        assert!(
            state.project.host.build_in_flight(),
            "a one-step bound cannot finish the reload's build"
        );
        let id = RequestId::from(91);
        state.project.pending_reload = Some(id.clone());
        state.cancel_pending_reload(&server, &id);
        assert!(
            state.project.pending_reload.is_none(),
            "the answer slot is released"
        );

        // One bounded step per call, exactly like the loop's build tick.
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }

        assert!(
            !state.project.host.input_completeness().watcher_degraded,
            "the terminal step withdraws the degraded fact even though the answer was cancelled"
        );
        assert_eq!(
            state
                .diagnostic_refresh
                .observation()
                .commits(crate::server::refresh::RefreshSource::BuildPublication),
            1,
            "the terminal publication takes the build-publication refresh path"
        );
        assert!(
            state.diagnostic_refresh.is_pending(),
            "that publication asked the client to refresh"
        );
    }

    /// A loader-side SDK-fact change with equal project/SDK models still moves
    /// the revision, refuses the finished answer and asks the client to
    /// refresh: `sdk-pkg.json` / the vendor validator are out-of-band reads like
    /// the toolchain schemas and the system-resource table.
    #[test]
    fn an_out_of_band_sdk_fact_change_moves_the_revision_and_asks_for_a_refresh() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path().join("project");
        copy_fixture_project(&project);
        let deveco = temp.path().join("deveco/api-1.0-ide-1.0.0");
        let sdk_package = deveco.join("sdk/default/sdk-pkg.json");
        std::fs::create_dir_all(sdk_package.parent().expect("sdk-pkg parent"))
            .expect("create the toolchain SDK directory");
        std::fs::write(
            &sdk_package,
            r#"{"data":{"platformVersion":"5.0.0","apiVersion":"12"}}"#,
        )
        .expect("write the SDK package identity");

        let config = ServerConfig::new(
            project.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_deveco_root(Some(deveco));
        let capabilities = lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                diagnostic: Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                    refresh_support: Some(true),
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        };
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&capabilities),
            &capabilities,
        )
        .expect("the fixture project loads");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }

        let page = project.join("entry/src/main/ets/pages/Index.ets");
        let before = state.project.host.snapshot();
        let page_id = before
            .file_id_for_path(&page)
            .expect("the fixture page is published");
        assert!(before.parse_id(page_id).is_some(), "the read is recorded");
        assert_eq!(before.dependencies_are_fresh(), DependencyVerdict::Fresh);
        let revision = state.project.host.revision();
        let digest = before.config().sdk_facts_digest.clone();

        // The installed SDK's identity file moves out of band. The project and
        // SDK models stay equal, and the schema registry/table are unchanged.
        std::fs::write(
            &sdk_package,
            r#"{"data":{"platformVersion":"5.0.1","apiVersion":"12"}}"#,
        )
        .expect("rewrite the SDK package identity");
        state.observe_reload(&server);
        state.reload_project(&server).expect("the fixture reloads");
        // A protocol reload owns the terminal answer; the test drives the
        // build directly, so it hands the terminal step the same id the request
        // handler would have recorded.
        state.project.pending_reload = Some(RequestId::from(9001));
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }

        assert_ne!(
            state.project.host.revision(),
            revision,
            "the out-of-band SDK fact change moves the revision"
        );
        assert_ne!(
            state.project.host.snapshot().config().sdk_facts_digest,
            digest,
            "the published SDK facts really changed"
        );
        assert_eq!(
            before.dependencies_are_fresh(),
            DependencyVerdict::Stale {
                reason: "a configuration, project or SDK input moved"
            },
            "the finished answer is refused"
        );

        let mut refreshes = 0usize;
        while let Ok(message) = client.receiver.try_recv() {
            if let Message::Request(request) = message
                && request.method == crate::server::refresh::DIAGNOSTIC_REFRESH_METHOD
            {
                refreshes += 1;
                client
                    .sender
                    .send(Message::Response(Response::new_ok(
                        request.id,
                        serde_json::Value::Null,
                    )))
                    .expect("answer the refresh request");
            }
        }
        assert_eq!(
            refreshes, 1,
            "the revision move earns exactly one diagnostic refresh"
        );
    }

    /// A navigation request that needs an unpublished input **waits for** the
    /// shared build instead of abandoning it.
    ///
    /// Before this change the prepared request ran
    /// `AnalysisHost::prepare_project_answer`, which abandoned the reload's
    /// in-flight cursor and synchronously re-walked the project; the reload was
    /// then answered as superseded. Now the request joins the build: the reload
    /// completes normally and is answered with its report, and the navigation
    /// request is answered from the generation that build published. No single
    /// request cancels another's work.
    #[test]
    fn an_incomplete_implementation_index_is_a_request_failed() {
        let failure = super::implementation_failure(
            crate::features::navigation_targets::NavigationUnavailable {
                message: "implementation index is incomplete: test".to_string(),
            },
        );
        assert_eq!(
            failure.code as i32,
            ErrorCode::RequestFailed as i32,
            "an incomplete implementation index is RequestFailed"
        );
        assert!(
            failure.message.contains("incomplete"),
            "the protocol failure carries the completeness reason: {}",
            failure.message
        );
    }

    #[test]
    fn a_navigation_request_waits_for_a_reload_build_instead_of_superseding_it() {
        use crate::analysis::loader::BatchBudget;

        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_step_budget(
            BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            },
            1,
        );
        let (server, client) = Connection::memory();
        let handle =
            std::thread::spawn(move || crate::server::run_connection(server.into_raw(), config));

        let params = lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: crate::text::path_to_uri(&fixture_project())
                    .parse()
                    .expect("workspace uri"),
                name: "fixture".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        };
        client
            .sender
            .send(request(1, "initialize", params))
            .expect("send initialize");
        assert!(
            receive_response(&client, 1).response_result.is_ok(),
            "the session starts"
        );
        client
            .sender
            .send(notify("initialized", lsp_types::InitializedParams {}))
            .expect("send initialized");
        client
            .sender
            .send(notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: document_uri(),
                        language_id: "arkts".to_string(),
                        version: 1,
                        text: std::fs::read_to_string(fixture_document()).expect("fixture text"),
                    },
                },
            ))
            .expect("send didOpen");

        // A reload the one-step bound cannot finish: it stays pending.
        client
            .sender
            .send(request(2, RELOAD_PROJECT_METHOD, ()))
            .expect("send reload");
        // A prepared request whose inputs the published table cannot prove: it
        // waits for the build in flight rather than superseding it.
        client
            .sender
            .send(request(
                3,
                "textDocument/definition",
                lsp_types::GotoDefinitionParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: lsp_types::TextDocumentIdentifier {
                            uri: document_uri(),
                        },
                        position: lsp_types::Position {
                            line: 0,
                            character: 6,
                        },
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            ))
            .expect("send definition");

        // The reload must still be answered — and now with its **report**,
        // because nothing superseded its build.
        let reload = receive_response(&client, 2);
        assert!(
            reload.response_result.is_ok(),
            "the reload's own build reaches its terminal step and answers: {reload:?}"
        );
        // The navigation request is answered too: it was parked on that build,
        // not refused by it.
        let definition = receive_response(&client, 3);
        assert!(
            definition.response_result.is_ok(),
            "the navigation request is answered from the published generation: {definition:?}"
        );

        client
            .sender
            .send(request(9, "shutdown", ()))
            .expect("send shutdown");
        let _ = receive_response(&client, 9);
        client.sender.send(notify("exit", ())).expect("send exit");
        let _ = handle.join();
    }

    // ------------------------------- background preparation

    /// The provider the preparation tests read through: an in-memory fixture
    /// (seeded from the repo's own fixture tree, so no test touches a user
    /// directory), a read counter, and a **gate** that blocks the next read
    /// until the test releases it.
    ///
    /// The gate is what makes "the state owner is not inside the provider read"
    /// deterministic: the test waits until the worker is inside the read instead
    /// of sleeping, and every assertion it makes next happens while that read is
    /// still blocked.
    #[derive(Debug)]
    struct GateIo {
        inner: crate::base_db::MemLoaderIo,
        reads: std::sync::atomic::AtomicUsize,
        /// The text reads this provider has served, and the directory reads:
        /// separate counters, because the injected-panic seam below arms itself
        /// on one kind at a time and a test asserts how far the worker got
        /// before it died.
        text_reads: std::sync::atomic::AtomicUsize,
        dir_reads: std::sync::atomic::AtomicUsize,
        canonical_dirs: std::sync::atomic::AtomicUsize,
        /// The read at which an **injected panic** fires, per kind: `0` is
        /// disarmed, `n` panics on the `n`th read of that kind. This is the
        /// controllable seam the background worker's failure path is driven
        /// through: the panic is raised inside the loader, on the
        /// worker's own thread, so no test depends on a real race.
        panic_text_at: std::sync::atomic::AtomicUsize,
        panic_dir_at: std::sync::atomic::AtomicUsize,
        /// Armed: the next read announces itself here and then waits.
        entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        /// Armed: the waiting read's receiver, kept so the wait cannot end on a
        /// disconnect.
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// The sender half of [`release`](Self::release).
        release_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl GateIo {
        fn new() -> GateIo {
            GateIo {
                inner: crate::base_db::MemLoaderIo::new(),
                reads: std::sync::atomic::AtomicUsize::new(0),
                text_reads: std::sync::atomic::AtomicUsize::new(0),
                dir_reads: std::sync::atomic::AtomicUsize::new(0),
                canonical_dirs: std::sync::atomic::AtomicUsize::new(0),
                panic_text_at: std::sync::atomic::AtomicUsize::new(0),
                panic_dir_at: std::sync::atomic::AtomicUsize::new(0),
                entered: std::sync::Mutex::new(None),
                release: std::sync::Mutex::new(None),
                release_tx: std::sync::Mutex::new(None),
            }
        }

        /// Seed the provider with `root`'s own tree: the project discovery reads
        /// the real directory (the repo's fixture), and every load reads through
        /// this provider, so a session over it sees the same files.
        fn seed_from_disk(&self, root: &Path) {
            fn walk(io: &crate::base_db::MemLoaderIo, dir: &Path) {
                for entry in std::fs::read_dir(dir).expect("a readable fixture directory") {
                    let entry = entry.expect("a fixture entry");
                    let path = entry.path();
                    if entry.file_type().expect("a fixture file type").is_dir() {
                        walk(io, &path);
                    } else if let Ok(text) = std::fs::read_to_string(&path) {
                        io.add_file(&path, text);
                    }
                }
            }
            walk(&self.inner, root);
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::Acquire)
        }

        fn text_reads(&self) -> usize {
            self.text_reads.load(Ordering::Acquire)
        }

        fn dir_reads(&self) -> usize {
            self.dir_reads.load(Ordering::Acquire)
        }

        fn canonical_dirs(&self) -> usize {
            self.canonical_dirs.load(Ordering::Acquire)
        }

        /// Arm the seam: the `nth` text read **from now on** panics (1 = the
        /// next one). The counter restarts with the arming, so the seam counts
        /// the worker's own reads and not the session's own startup traffic.
        fn panic_at_text_read(&self, nth: usize) {
            self.text_reads.store(0, Ordering::Release);
            self.panic_text_at.store(nth, Ordering::Release);
        }

        /// Disarm the seam, so a later build in the same session can succeed.
        fn disarm_panic(&self) {
            self.panic_text_at.store(0, Ordering::Release);
            self.panic_dir_at.store(0, Ordering::Release);
        }

        /// Raise the injected panic when this read is the armed one.
        fn inject_panic(&self, armed: &std::sync::atomic::AtomicUsize, read: usize, kind: &str) {
            if armed.load(Ordering::Acquire) == read {
                panic!(
                    "the injected loader panic fired on {kind} read {read} at \
                     /srv/private/project/src/secret.ets"
                );
            }
        }

        fn clear_reads(&self) {
            self.reads.store(0, Ordering::Release);
        }

        /// Arm the gate. The returned receiver fires when the worker is inside
        /// the read; the read stays blocked until [`release`](Self::release).
        fn arm(&self) -> std::sync::mpsc::Receiver<()> {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *self.entered.lock().expect("gate lock") = Some(entered_tx);
            *self.release.lock().expect("gate lock") = Some(release_rx);
            *self.release_tx.lock().expect("gate lock") = Some(release_tx);
            entered_rx
        }

        /// Let the blocked read continue.
        fn release(&self) {
            if let Some(tx) = self.release_tx.lock().expect("gate lock").take() {
                let _ = tx.send(());
            }
        }

        fn gate(&self) {
            let entered = self.entered.lock().expect("gate lock").take();
            if let Some(entered) = entered {
                let _ = entered.send(());
                let release = self.release.lock().expect("gate lock").take();
                if let Some(release) = release {
                    let _ = release.recv();
                }
            }
        }
    }

    impl crate::base_db::LoaderIo for GateIo {
        fn read_text(
            &self,
            file: &Path,
        ) -> Result<std::sync::Arc<str>, crate::base_db::InputError> {
            let read = self.text_reads.fetch_add(1, Ordering::AcqRel) + 1;
            self.reads.fetch_add(1, Ordering::AcqRel);
            self.inject_panic(&self.panic_text_at, read, "text");
            self.gate();
            self.inner.read_text(file)
        }

        fn file_size(&self, file: &Path) -> Option<u64> {
            self.inner.file_size(file)
        }

        fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
            self.canonical_dirs.fetch_add(1, Ordering::AcqRel);
            self.inner.canonical_dir(dir)
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            limit: usize,
            after: Option<&crate::base_db::DirCursor>,
        ) -> Result<crate::base_db::DirPage, crate::base_db::InputError> {
            let read = self.dir_reads.fetch_add(1, Ordering::AcqRel) + 1;
            self.reads.fetch_add(1, Ordering::AcqRel);
            self.inject_panic(&self.panic_dir_at, read, "directory");
            self.gate();
            self.inner.read_dir_page(dir, limit, after)
        }
    }

    /// A session whose project table is **incomplete** and has no build in
    /// flight: the initial stepped preload is abandoned, which is the state a
    /// session that never proved its table reaches (and the state a background
    /// preparation exists for).
    fn unproven_session(
        config: &ServerConfig,
        io: std::sync::Arc<GateIo>,
        server: &Connection,
    ) -> ServerState {
        let mut state = ServerState::new(
            config,
            configured_scope(config),
            io,
            server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        state.project.host.abandon_project_build();
        assert!(!state.project.host.build_in_flight());
        assert!(
            !state.project.host.project_inputs_complete(),
            "the fixture starts with an unproven table, so a preparation is owed"
        );
        state
    }

    /// The definition request the preparation tests dispatch.
    fn definition_request(id: i32) -> Request {
        Request::new(
            RequestId::from(id),
            "textDocument/definition".to_string(),
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: document_uri(),
                    },
                    position: lsp_types::Position {
                        line: 0,
                        character: 6,
                    },
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )
    }

    /// The semantic-tokens request the cancellation test dispatches: the same
    /// preparation gate `definition` takes, so a parked request is
    /// deterministic rather than a race with a fast compute.
    fn semantic_tokens_request(id: i32) -> Request {
        Request::new(
            RequestId::from(id),
            "textDocument/semanticTokens/full".to_string(),
            lsp_types::SemanticTokensParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: document_uri(),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )
    }

    /// Dispatch `request` through the capability that serves its method, with a
    /// claim the loop would have registered. Returns whether the request was
    /// **deferred** to a background preparation (its claim moved into the queue)
    /// or handled to its answer.
    fn dispatch_request(
        state: &mut ServerState,
        server: &Connection,
        cancels: &Cancellation,
        pool: &TaskPool,
        handlers: &[Box<dyn RequestHandler>],
        request: Request,
    ) -> bool {
        let id = request.id.clone();
        let method = request.method.clone();
        let handler = handlers
            .iter()
            .find(|handler| handler.method() == method)
            .expect("the capability is in the table");
        let mut claim = Some(AnswerClaim::new(cancels, &id));
        let mut ctx = RequestContext {
            connection: server,
            state,
            cancels,
            pool,
            claim: &mut claim,
        };
        let exit = handler
            .handle(&mut ctx, request)
            .expect("dispatching a request does not end the session");
        assert!(!exit, "a request is never the exit notification");
        let deferred = ctx.claim.is_none();
        // A handler that answered left the claim in the slot; dropping it closes
        // the entry exactly as the loop's own drop does.
        drop(ctx.claim.take());
        deferred
    }

    /// The next `count` response frames, skipping traces.
    ///
    /// The pool answers a shared build's waiters **concurrently**, so a test that
    /// needs several must read them in arrival order: `receive_response` discards
    /// the ids it is not waiting for.
    fn receive_any_responses(connection: &Connection, count: usize) -> Vec<Response> {
        let mut responses = Vec::new();
        while responses.len() < count {
            let message = connection
                .receiver
                .recv_timeout(MESSAGE_WAIT)
                .unwrap_or_else(|error| {
                    panic!(
                        "only {} of {count} responses arrived within {MESSAGE_WAIT:?}: {error}",
                        responses.len()
                    )
                });
            if decode_log_message(&message).is_some() {
                continue;
            }
            if let Message::Response(response) = message {
                responses.push(response);
            }
        }
        responses
    }

    /// Wait for the running preparation's worker to finish (a failure detector,
    /// never a sleep) and settle it on the state owner.
    fn settle(
        state: &mut ServerState,
        server: &Connection,
        cancels: &Cancellation,
        pool: &TaskPool,
        handlers: &[Box<dyn RequestHandler>],
    ) {
        let deadline = std::time::Instant::now() + MESSAGE_WAIT;
        while !state.preparation_ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "the background preparation never finished"
            );
            std::thread::yield_now();
        }
        state
            .settle_preparation(server, cancels, pool, handlers)
            .expect("settling a finished preparation publishes it");
        if state.project.preparation.candidates.is_some() {
            settle(state, server, cancels, pool, handlers);
        }
    }

    /// A prepared request over a project whose table is already proved reads
    /// **nothing**: the demand is a pure check, the answer comes from the
    /// published inputs, and no background build runs at all ( hot
    /// path).
    #[test]
    fn a_prepared_request_over_a_proved_table_reads_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        // Prove the table the way the session's own stepped build does.
        state.project.host.begin_project_build();
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(state.project.host.project_inputs_complete());

        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        io.clear_reads();
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(21),
        );
        assert!(
            !deferred,
            "a proved table needs no preparation, so the request is answered directly"
        );
        assert!(state.project.preparation.running.is_none());
        let response = receive_response(&client, 21);
        assert!(
            response.response_result.is_ok(),
            "the answer comes from the published inputs: {response:?}"
        );
        assert_eq!(
            io.reads(),
            0,
            "a prepared request over a proved table performs no provider read"
        );
    }

    #[test]
    fn saturated_preparation_refuses_before_io_and_does_not_retry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let release = state.project.host.saturate_retirement_for_test();
        let reads = io.reads();
        let builds = state.project.preparation.builds;

        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(22),
        );
        assert!(!deferred, "admission refusal is an immediate terminal");
        assert_eq!(io.reads(), reads, "no provider scan started");
        assert_eq!(state.project.preparation.builds, builds);
        assert!(state.project.preparation.running.is_none());
        assert!(
            !state.project.host.project_preparation_owed(),
            "this revision records the refused terminal"
        );

        let response = receive_response(&client, 22);
        let error = response
            .response_result
            .expect_err("the waiter receives one explicit refusal");
        assert_eq!(error.code, ErrorCode::RequestFailed as i32);
        assert!(error.message.contains("retired-generation"));

        drop(release);
        assert!(state.project.host.quiesce_retired_generations(MESSAGE_WAIT));
    }

    #[test]
    fn stepped_reload_keeps_its_terminal_reservation_after_admission() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, _client) = Connection::memory();
        let mut state = unproven_session(&config, io, &server);
        let old_revision = state.project.host.revision();

        state
            .reload_project(&server)
            .expect("the stepped reload is admitted");
        assert!(state.project.host.build_in_flight());
        let release = state.project.host.saturate_retirement_for_test();
        for _ in 0..64 {
            if !state.project.host.build_in_flight() {
                break;
            }
            state.advance_project_build(&server);
        }
        assert!(
            !state.project.host.build_in_flight(),
            "the build terminates"
        );

        assert!(
            state.project.project_targets.is_some(),
            "the terminal publication used the held reservation instead of refusing"
        );
        assert!(state.project.host.snapshot().project_inputs_complete());
        assert!(
            state.project.host.revision() > old_revision,
            "the rediscovery and terminal publication are one admitted sequence"
        );

        drop(release);
        assert!(state.project.host.quiesce_retired_generations(MESSAGE_WAIT));
    }

    #[test]
    fn refused_resource_document_notifications_keep_dispatch_accounting_unchanged() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, _client) = Connection::memory();
        let mut state = unproven_session(&config, io, &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let uri = crate::text::path_to_uri(&fixture_project().join("build-profile.json5"));
        let edit_version = 1;
        let open = notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri.parse().expect("file URI"),
                    language_id: "json5".to_owned(),
                    version: edit_version,
                    text: "{ \"app\": {} }\n".to_owned(),
                },
            },
        );
        let before = state.project.private_inputs.stats();
        let revision = state.project.host.revision();
        let release = state.project.host.saturate_retirement_for_test();
        let mut claim = None;
        handle_message(
            &server,
            &mut state,
            &cancels,
            &pool,
            &handlers,
            open.clone(),
            &mut claim,
        )
        .expect("a refused notification is not a session failure");
        assert!(state.project.host.document(&uri).is_none());
        assert_eq!(state.project.host.revision(), revision);
        assert_eq!(
            state.project.private_inputs.stats().active_input_bytes,
            before.active_input_bytes
        );
        assert_eq!(
            state.project.private_inputs.stats().reserved_input_bytes,
            before.reserved_input_bytes
        );

        drop(release);
        assert!(state.project.host.quiesce_retired_generations(MESSAGE_WAIT));
        handle_message(
            &server, &mut state, &cancels, &pool, &handlers, open, &mut claim,
        )
        .expect("the admitted open succeeds");
        assert!(state.project.host.document(&uri).is_some());

        let before = state.project.private_inputs.stats();
        let revision = state.project.host.revision();
        let desynchronised = state.project.desynchronised.clone();
        let release = state.project.host.saturate_retirement_for_test();
        let save = notify(
            "textDocument/didSave",
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("file URI"),
                },
                text: None,
            },
        );
        handle_message(
            &server, &mut state, &cancels, &pool, &handlers, save, &mut claim,
        )
        .expect("a refused save is contained");
        assert_eq!(state.project.host.revision(), revision);
        assert_eq!(
            state.project.private_inputs.stats().active_input_bytes,
            before.active_input_bytes
        );

        let close = notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("file URI"),
                },
            },
        );
        handle_message(
            &server, &mut state, &cancels, &pool, &handlers, close, &mut claim,
        )
        .expect("a refused close is contained");
        assert!(state.project.host.document(&uri).is_some());
        assert_eq!(state.project.host.revision(), revision);
        assert_eq!(
            state.project.private_inputs.stats().active_input_bytes,
            before.active_input_bytes
        );
        assert_eq!(state.project.desynchronised, desynchronised);

        drop(release);
        assert!(state.project.host.quiesce_retired_generations(MESSAGE_WAIT));
    }

    /// The state owner hands the request off to a background build and keeps
    /// serving: with the provider deliberately blocking that build's read, a
    /// later control message is still handled, deterministically.
    #[test]
    fn the_state_owner_serves_control_messages_while_a_preparation_blocks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        let entered = io.arm();
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(22),
        );
        assert!(deferred, "the unproven table defers the request");
        assert_eq!(state.project.preparation.deferred.len(), 1);
        assert!(state.project.preparation.running.is_some());
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker reached the provider read");
        // The provider read is still blocked. The state owner is not inside it:
        // a control message is handled to its answer here.
        let uri = crate::text::path_to_uri(&fixture_document());
        handle_message(
            &server,
            &mut state,
            &cancels,
            &pool,
            &handlers,
            notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: uri.parse().expect("a valid fixture uri"),
                        language_id: "arkts".to_string(),
                        version: 1,
                        text: "export const live = 1;\n".to_string(),
                    },
                },
            ),
            &mut None,
        )
        .expect("a control message is handled while the build blocks");
        assert!(
            state.project.host.document(&uri).is_some(),
            "the didOpen was applied while the preparation's read was still blocked"
        );
        io.release();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let response = receive_response(&client, 22);
        assert!(
            response.response_result.is_ok(),
            "the deferred request is answered once the build publishes: {response:?}"
        );
        assert!(state.project.preparation.deferred.is_empty());
        assert!(state.project.preparation.running.is_none());
    }

    /// One generation, one build: every request that needs the same
    /// preparation joins the build already running.
    #[test]
    fn preparation_demands_for_one_generation_coalesce_into_one_build() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        let entered = io.arm();
        for id in [31, 32, 33] {
            let deferred = dispatch_request(
                &mut state,
                &server,
                &cancels,
                &pool,
                &handlers,
                definition_request(id),
            );
            assert!(deferred, "an unproven table defers every demand");
        }
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker reached the provider read");
        assert_eq!(state.project.preparation.deferred.len(), 3);
        assert_eq!(
            state.project.preparation.builds, 1,
            "three demands for one generation start one build"
        );
        io.release();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let responses = receive_any_responses(&client, 3);
        for id in [31, 32, 33] {
            assert!(
                responses
                    .iter()
                    .any(|response| response.id == RequestId::from(id)
                        && response.response_result.is_ok()),
                "request {id} is answered from the shared build: {responses:?}"
            );
        }
        assert_eq!(state.project.preparation.builds, 1);
        assert!(state.project.preparation.deferred.is_empty());
    }

    /// A build that read a path the state owner has since moved must not write
    /// its older value back: the stale entry is dropped and the newer state is
    /// what the session serves.
    #[test]
    fn a_stale_preparation_cannot_write_over_newer_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, _client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        let entered = io.arm();
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(41),
        );
        assert!(deferred);
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker reached the provider read");

        // The state owner moves a path the build also planned to publish — the
        // same shape a watcher-applied disk change or a newer save has.
        let anchor = fixture_document();
        let newer = "export const liveVersion = 2;\n";
        let mut transaction = crate::base_db::InputTransaction::new();
        transaction.set_file(
            &anchor,
            std::sync::Arc::from(newer),
            None,
            Some(crate::text::LanguageKind::ArkTs),
        );
        state.project.host.apply(transaction);
        io.release();
        settle(&mut state, &server, &cancels, &pool, &handlers);

        let snapshot = state.project.host.snapshot();
        let published = snapshot
            .file_input(&anchor)
            .expect("the path is published")
            .text
            .shared();
        assert_eq!(
            &*published, newer,
            "the build's older read of a moved path is dropped, not written back"
        );
    }

    #[test]
    fn references_wait_for_startup_surface_even_with_a_complete_project_table() {
        let project = posting_fixture_project();
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(project.path());
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            io,
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("project");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(state.project.host.project_inputs_complete());
        let (uri, position, expected) = live_references(&state, project.path());
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        state
            .settle_preparation(&server, &cancels, &pool, &handlers)
            .unwrap();
        state.begin_preparation(BuildKind::StartupImportSurface, Vec::new());
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(832, &uri, position),
        );
        assert!(
            deferred,
            "the references snapshot must follow the running publication"
        );
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let response = receive_response(&client, 832);
        let result = response
            .response_result
            .expect("references answer after publication");
        assert_eq!(result, serde_json::to_value(expected).unwrap());
    }

    ///  cold gate, first half: a **provably local** reference
    /// request answers from the queried document alone, even while the project
    /// table is incomplete and a startup import-surface build is running. The
    /// historical gate deferred such a request for a whole-project preparation
    /// it could not need.
    #[test]
    fn provably_local_references_answer_without_project_preparation() {
        let project = posting_fixture_project();
        let local_rel = "entry/src/main/ets/pages/Local.ets";
        let local_text = "\
function compute(): number {
  const local = 1;
  return local + local;
}
export const done = compute();
";
        std::fs::write(project.path().join(local_rel), local_text).expect("write the local page");
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(project.path());
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            io,
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("project");
        state.project.host.abandon_project_build();
        assert!(
            !state.project.host.project_inputs_complete(),
            "the fixture starts with an unproven table, so the project gate is owed"
        );
        let page = project.path().join(local_rel);
        let forward = crate::text::path_to_uri(&page);
        let uri: lsp_types::Uri = forward.parse().expect("page uri");
        state
            .project
            .host
            .open(Document::from_path(forward.clone(), &page, 1, local_text));
        state.publish_input_commit(&server, RefreshSource::DocumentEdit);
        let snapshot = state.project.host.snapshot();
        let position = arkts_lsp_test_support::coords::position_of(local_text, "local", 1);
        let live = crate::features::references::references(
            &snapshot,
            &crate::text::path_to_uri(&page),
            position,
            true,
        );
        assert_eq!(live.len(), 3, "the declaration and its two uses");

        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(8801, &uri, position),
        );
        assert!(
            !deferred,
            "a provably local answer needs no project preparation"
        );
        let response = receive_response(&client, 8801);
        assert_eq!(
            response.response_result.expect("the local answer"),
            serde_json::to_value(live).expect("serializable live answer")
        );
        assert_eq!(
            state.project.preparation.builds, 0,
            "the cold gate started no background build"
        );
        assert!(!state.project.host.build_in_flight());
    }

    ///  cold gate, second half: a **static module specifier** whose
    /// target is a project source file answers its specifier edges without
    /// waiting for the startup import surface. The historical gate deferred the
    /// request for the whole surface the module edges do not read.
    #[test]
    fn static_specifier_references_answer_without_the_startup_surface() {
        let project = posting_fixture_project();
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(project.path());
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            io,
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("project");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(state.project.host.project_inputs_complete());
        let page = project.path().join("entry/src/main/ets/pages/Index.ets");
        let text = std::fs::read_to_string(&page).expect("read the fixture page");
        let forward = crate::text::path_to_uri(&page);
        let uri: lsp_types::Uri = forward.parse().expect("page uri");
        let position = arkts_lsp_test_support::coords::position_of(&text, "../lib", 0);
        let expected = vec![lsp_types::Location {
            uri: forward.parse().expect("page uri"),
            range: arkts_lsp_test_support::coords::range_of(&text, "../lib", 0),
        }];
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        state
            .settle_preparation(&server, &cancels, &pool, &handlers)
            .expect("settle");
        state.begin_preparation(BuildKind::StartupImportSurface, Vec::new());
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(8802, &uri, position),
        );
        assert!(
            !deferred,
            "the specifier edges do not wait for the SDK import surface"
        );
        let response = receive_response(&client, 8802);
        assert_eq!(
            response.response_result.expect("the specifier answer"),
            serde_json::to_value(expected).expect("serializable expected answer")
        );
        settle(&mut state, &server, &cancels, &pool, &handlers);
    }

    /// The dynamic half of the specifier gate: a caret inside an established
    /// `import('…')` literal answers the same specifier-edge set as a static
    /// clause and does not wait for the startup import surface either.
    #[test]
    fn dynamic_specifier_references_answer_without_the_startup_surface() {
        let project = posting_fixture_project();
        let lazy_rel = "entry/src/main/ets/pages/Lazy.ets";
        let lazy_text = "export const loaded = import('../lib');\n";
        std::fs::write(project.path().join(lazy_rel), lazy_text).expect("write the lazy page");
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(project.path());
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            io,
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("project");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(state.project.host.project_inputs_complete());
        let index = project.path().join("entry/src/main/ets/pages/Index.ets");
        let index_text = std::fs::read_to_string(&index).expect("read the fixture page");
        let lazy = project.path().join(lazy_rel);
        let lazy_uri: lsp_types::Uri = crate::text::path_to_uri(&lazy).parse().expect("page uri");
        let position = arkts_lsp_test_support::coords::position_of(lazy_text, "../lib", 0);
        let mut expected = vec![
            lsp_types::Location {
                uri: crate::text::path_to_uri(&index).parse().expect("page uri"),
                range: arkts_lsp_test_support::coords::range_of(&index_text, "../lib", 0),
            },
            lsp_types::Location {
                uri: lazy_uri.clone(),
                range: arkts_lsp_test_support::coords::range_of(lazy_text, "../lib", 0),
            },
        ];
        expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        state
            .settle_preparation(&server, &cancels, &pool, &handlers)
            .expect("settle");
        state.begin_preparation(BuildKind::StartupImportSurface, Vec::new());
        let gate = crate::features::references::cold_gate(
            &state.project.host.snapshot(),
            &crate::text::path_to_uri(&lazy),
            position,
        );
        assert_eq!(
            gate,
            crate::features::references::ReferencesGate::DynamicSpecifier,
            "the fixture literal must classify as a dynamic specifier"
        );
        let deferred = dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(8804, &lazy_uri, position),
        );
        assert!(
            !deferred,
            "the dynamic specifier edges do not wait for the SDK import surface"
        );
        let response = receive_response(&client, 8804);
        assert_eq!(
            response
                .response_result
                .expect("the dynamic specifier answer"),
            serde_json::to_value(expected).expect("serializable expected answer")
        );
        settle(&mut state, &server, &cancels, &pool, &handlers);
    }

    /// The cold gate is conservative: a specifier the resolver does **not**
    /// select keeps the historical startup-surface wait, because an
    /// unpublished SDK/package input may be exactly why it does not resolve —
    /// a missing publication must never be read as "no edges".
    #[test]
    fn unresolved_specifier_references_keep_the_historical_startup_wait() {
        let project = posting_fixture_project();
        let broken_rel = "entry/src/main/ets/pages/Broken.ets";
        let broken_text = "import './missing';\nexport const kept = 1;\n";
        std::fs::write(project.path().join(broken_rel), broken_text)
            .expect("write the broken page");
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            project.path().to_path_buf(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(project.path());
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            io,
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("project");
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        let page = project.path().join(broken_rel);
        let forward = crate::text::path_to_uri(&page);
        let uri: lsp_types::Uri = forward.parse().expect("page uri");
        let position = arkts_lsp_test_support::coords::position_of(broken_text, "./missing", 0);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        state
            .settle_preparation(&server, &cancels, &pool, &handlers)
            .expect("settle");
        state.begin_preparation(BuildKind::StartupImportSurface, Vec::new());
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            references_request(8803, &uri, position),
        ));
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let response = receive_response(&client, 8803);
        assert_eq!(
            response
                .response_result
                .expect("the after-publication answer"),
            serde_json::json!([])
        );
    }

    #[test]
    fn startup_surface_keeps_running_when_its_last_foreground_waiter_cancels() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let entered = io.arm();
        state.begin_preparation(BuildKind::StartupImportSurface, vec![fixture_document()]);
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("startup worker reached IO");
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(831)
        ));
        assert_eq!(
            state.project.preparation.builds, 1,
            "the request joined startup's build"
        );
        cancels.cancel(&RequestId::from(831));
        state.cancel_deferred(&server, &RequestId::from(831));
        let response = receive_response(&client, 831);
        assert!(response.response_result.is_err());
        assert!(
            !state
                .project
                .preparation
                .running
                .as_ref()
                .expect("startup build")
                .is_cancelled()
        );
        io.release();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        assert!(state.project.preparation.running.is_none());
        assert!(state.project.host.import_surface_attempted());
    }

    /// A semantic-tokens request cancelled while it waits for its preparation
    /// is answered `RequestCanceled`, and the cancelled computation never
    /// reaches the delta cache: a base the client never received must not be
    /// retained.
    #[test]
    fn a_cancelled_semantic_tokens_request_answers_request_canceled_and_caches_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let entered = io.arm();
        assert!(
            dispatch_request(
                &mut state,
                &server,
                &cancels,
                &pool,
                &handlers,
                semantic_tokens_request(841),
            ),
            "an unproven table parks the semantic-tokens request"
        );
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the preparation reached its provider read");
        cancels.cancel(&RequestId::from(841));
        state.cancel_deferred(&server, &RequestId::from(841));
        let response = receive_response(&client, 841);
        let error = response
            .response_result
            .expect_err("a cancelled request is refused");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(
            state
                .project
                .semantic_tokens
                .lock()
                .expect("the cache")
                .len(),
            0,
            "the cancelled computation never retained an answer"
        );
        io.release();
        settle(&mut state, &server, &cancels, &pool, &handlers);
        assert!(state.project.preparation.running.is_none());
        assert!(state.project.preparation.deferred.is_empty());
    }

    /// A request the client cancelled while it waited is answered promptly, and
    /// the shared build is cancelled only when **its last** waiter is gone
    /// (; policy that one request never cancels another's
    /// build).
    #[test]
    fn a_cancelled_waiter_is_answered_and_only_an_unclaimed_build_is_stopped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        let entered = io.arm();
        for id in [51, 52] {
            assert!(dispatch_request(
                &mut state,
                &server,
                &cancels,
                &pool,
                &handlers,
                definition_request(id),
            ));
        }
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker reached the provider read");

        // The client cancels the first waiter: it is answered `RequestCanceled`
        // while the build is still blocked, and the build keeps running for the
        // second waiter.
        handle_message(
            &server,
            &mut state,
            &cancels,
            &pool,
            &handlers,
            notify("$/cancelRequest", serde_json::json!({ "id": 51 })),
            &mut None,
        )
        .expect("a cancellation is a notification, not a session error");
        let cancelled = receive_response(&client, 51);
        let error = cancelled
            .response_result
            .expect_err("a cancelled waiter is refused");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(state.project.preparation.deferred.len(), 1);
        assert!(
            !state
                .project
                .preparation
                .running
                .as_ref()
                .expect("the build still runs")
                .is_cancelled(),
            "one cancelled waiter must not cancel a build another waiter needs"
        );

        // The last waiter goes: the shared build is stopped, because nobody is
        // waiting for it any more.
        handle_message(
            &server,
            &mut state,
            &cancels,
            &pool,
            &handlers,
            notify("$/cancelRequest", serde_json::json!({ "id": 52 })),
            &mut None,
        )
        .expect("a cancellation is a notification, not a session error");
        let cancelled = receive_response(&client, 52);
        let error = cancelled
            .response_result
            .expect_err("a cancelled waiter is refused");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert!(state.project.preparation.deferred.is_empty());
        assert!(
            state
                .project
                .preparation
                .running
                .as_ref()
                .expect("the build is still tracked")
                .is_cancelled(),
            "the build whose last waiter was cancelled stops reading"
        );
        io.release();
    }

    /// A request still waiting for a preparation when the session ends is
    /// answered rather than left waiting, and the worker is stopped.
    #[test]
    fn a_deferred_request_is_answered_when_the_session_shuts_down() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        let entered = io.arm();
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(61),
        ));
        entered
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker reached the provider read");
        state.abandon_deferred(&server);
        let response = receive_response(&client, 61);
        let error = response
            .response_result
            .expect_err("a request the session ends on is refused");
        assert_eq!(error.code, ErrorCode::RequestFailed as i32, "{error:?}");
        assert!(
            state.project.preparation.running.is_none(),
            "the session drops the build it will never finish"
        );
        io.release();
    }

    // --------------------------- background build failure

    /// One response per waiter and no second answer: read every frame that
    /// arrives before the deadline, letting the session's trace lines through,
    /// and fail on a response nobody should have been sent.
    fn assert_no_further_responses(connection: &Connection) {
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            match connection.receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(message) => assert!(
                    decode_log_message(&message).is_some(),
                    "a settled build answers no request a second time: {message:?}"
                ),
                Err(_) => return,
            }
        }
    }

    /// The client trace of a panicked background build never copies the panic
    /// payload: the injected payload carries an absolute private path, and the
    /// trace must keep only the category/recovery and point at stderr.
    #[test]
    fn a_panicked_worker_build_trace_redacts_the_payload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        io.panic_at_text_read(1);
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(74),
        ));
        settle(&mut state, &server, &cancels, &pool, &handlers);

        let (response, traces) = receive_response_with_traces(&client, 74);
        assert_eq!(
            response
                .response_result
                .expect_err("the failed build refuses its waiter")
                .code,
            ErrorCode::RequestFailed as i32
        );
        let trace = traces
            .iter()
            .find(|trace| trace.contains("worker panicked"))
            .unwrap_or_else(|| panic!("the failure trace arrived: {traces:?}"));
        assert!(
            trace.contains("panic detail was written to the server's stderr"),
            "the trace says where the redacted payload went: {trace}"
        );
        assert!(
            !trace.contains("secret.ets")
                && !trace.contains("/srv/private")
                && !trace.contains("injected loader panic"),
            "the trace carries no panic payload, source marker or private path: {trace}"
        );
    }

    /// A worker that **panics** inside its load is a failed build: every request
    /// waiting on it is refused exactly once, the session keeps no running
    /// build, the failure is not retried on its own, and the session goes on
    /// serving — a later request starts a new build and is answered from it
    /// ( Medium finding: the panic left `preparation.running` set
    /// forever).
    #[test]
    fn a_panicked_worker_build_is_a_failure_every_waiter_sees_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        // The seam: the worker panics on its **first** provider read, inside the
        // anchored step — the earliest point in `run` a load can die.
        io.panic_at_text_read(1);
        for id in [71, 72, 73] {
            assert!(
                dispatch_request(
                    &mut state,
                    &server,
                    &cancels,
                    &pool,
                    &handlers,
                    definition_request(id),
                ),
                "an unproven table defers every demand"
            );
        }
        assert_eq!(
            state.project.preparation.builds, 1,
            "three demands, one build"
        );
        assert_eq!(state.project.preparation.deferred.len(), 3);

        settle(&mut state, &server, &cancels, &pool, &handlers);

        let responses = receive_any_responses(&client, 3);
        for id in [71, 72, 73] {
            let mine: Vec<&Response> = responses
                .iter()
                .filter(|response| response.id == RequestId::from(id))
                .collect();
            assert_eq!(
                mine.len(),
                1,
                "request {id} is answered exactly once: {responses:?}"
            );
            let error = mine[0]
                .response_result
                .as_ref()
                .expect_err("a failed build refuses its waiters");
            assert_eq!(error.code, ErrorCode::RequestFailed as i32, "{error:?}");
            assert!(
                error.message.contains("failed") && error.message.contains("worker panicked"),
                "the refusal says the build failed: {error:?}"
            );
            assert!(
                cancels.token(&RequestId::from(id)).is_none(),
                "the answer closed request {id}'s cancellation entry exactly once"
            );
        }
        assert!(
            state.project.preparation.running.is_none(),
            "a failed build is not left as the running one"
        );
        assert!(state.project.preparation.deferred.is_empty());
        assert_eq!(
            state.project.preparation.builds, 1,
            "the state owner does not retry a failed build on its own"
        );
        assert!(
            !state.preparation_ready(),
            "a failed build leaves the loop nothing to settle"
        );
        assert_no_further_responses(&client);

        // The session is still serviceable: the same session, a new request, a
        // new build — and this time an answer.
        io.disarm_panic();
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(74),
        ));
        assert_eq!(
            state.project.preparation.builds, 2,
            "a request after the failure starts its own build"
        );
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let response = receive_response(&client, 74);
        assert!(
            response.response_result.is_ok(),
            "the session answers a prepared request after a failed build: {response:?}"
        );
        assert!(state.project.preparation.running.is_none());
        assert!(state.project.preparation.deferred.is_empty());
    }

    /// The same containment for a worker that dies **late**, after it has
    /// already read: a panic deep in the walk is a failed build exactly like an
    /// early one, and the load's own progress does not turn it into a
    /// publication.
    #[test]
    fn a_late_worker_panic_is_the_same_terminal_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        // The seam: the panic fires on the **second text read**, so the anchored
        // document is
        // already behind the worker when it dies. The point is a *late* death,
        // not the particular read kind: the load's progress must not turn a
        // worker panic into a publication.
        io.panic_at_text_read(2);
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(81),
        ));
        settle(&mut state, &server, &cancels, &pool, &handlers);

        assert!(
            io.text_reads() >= 2,
            "the worker had already read the anchored document and one more file when it died: \
             {} text reads",
            io.text_reads()
        );
        assert!(
            io.dir_reads() >= 1,
            "the worker had listed directories before it died: {} dir reads",
            io.dir_reads()
        );
        let response = receive_response(&client, 81);
        let error = response
            .response_result
            .expect_err("a late failure is still a failure");
        assert_eq!(error.code, ErrorCode::RequestFailed as i32, "{error:?}");
        assert!(
            error.message.contains("failed"),
            "the refusal says the build failed: {error:?}"
        );
        assert!(state.project.preparation.running.is_none());
        assert!(state.project.preparation.deferred.is_empty());
        assert_eq!(state.project.preparation.builds, 1);
    }

    /// A failed build the session ends on is cleaned up once: the waiting
    /// request is answered by the shutdown, and the failure that follows finds
    /// no running build and nobody left to answer.
    #[test]
    fn a_failed_build_the_session_ends_on_is_cleaned_up() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        io.panic_at_text_read(1);
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(91),
        ));
        // The session ends while the (failing) build is still the running one.
        state.abandon_deferred(&server);
        let response = receive_response(&client, 91);
        let error = response
            .response_result
            .expect_err("a request the session ends on is refused");
        assert_eq!(error.code, ErrorCode::RequestFailed as i32, "{error:?}");
        assert!(state.project.preparation.running.is_none());
        // Settling after the cleanup is a no-op: the failed worker is not the
        // running build any more, so nothing is answered twice.
        state
            .settle_preparation(&server, &cancels, &pool, &handlers)
            .expect("settling a session with no running build is a no-op");
        assert_no_further_responses(&client);
    }

    // --------------------------- project target enumeration

    /// Only a project build's publication writes the held check targets, and an
    /// empty enumeration **replaces** the previous generation's list instead of
    /// being ignored — so the pull has nothing stale to plan over — while an
    /// import-surface publication leaves the held list alone. The non-empty path
    /// is driven end to end by a real build over the fixture.
    #[test]
    fn a_project_publication_replaces_the_held_targets_even_when_empty() {
        use crate::analysis::loader::{LoadReport, ProjectLoad};

        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let io = std::sync::Arc::new(GateIo::new());
        io.seed_from_disk(&fixture_project());
        let (server, _client) = Connection::memory();
        let mut state = unproven_session(&config, std::sync::Arc::clone(&io), &server);
        let cancels = Cancellation::new();
        let pool = TaskPool::new(2);
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);

        // A previous generation's enumeration, held while the new project state
        // has not published one. A path the project no longer holds makes the
        // replacement observable.
        let stale = PathBuf::from("/workspace/project/entry/src/main/ets/pages/Removed.ets");
        state.note_project_targets(Some(vec![stale.clone()]));
        assert_eq!(
            state.project.project_targets.as_deref(),
            Some([stale.clone()].as_slice())
        );

        // An import-surface publication carries no enumeration: the held list is
        // untouched.
        state.note_project_targets(None);
        assert_eq!(
            state.project.project_targets.as_deref(),
            Some([stale.clone()].as_slice()),
            "an import-surface build does not rewrite the check targets"
        );

        // A real project build publishes its own enumeration over the fixture.
        assert!(dispatch_request(
            &mut state,
            &server,
            &cancels,
            &pool,
            &handlers,
            definition_request(101),
        ));
        settle(&mut state, &server, &cancels, &pool, &handlers);
        let published = state
            .project
            .project_targets
            .clone()
            .expect("a project build published an enumeration");
        assert!(
            !published.is_empty(),
            "the fixture project has check targets to enumerate"
        );
        assert!(
            !published.contains(&stale),
            "the new generation's list replaced the old one: {published:?}"
        );

        // A project publication that enumerated nothing is still a publication:
        // it clears the list rather than leaving the previous generation's.
        state.publish_finished_build(
            &server,
            &ProjectLoad {
                targets: Vec::new(),
                report: LoadReport::default(),
                terminal: crate::analysis::loader::ProjectLoadTerminal::Published,
            },
        );
        assert_eq!(
            state.project.project_targets,
            Some(Vec::new()),
            "an empty enumeration clears the previous generation's targets"
        );
        assert!(
            state
                .project
                .project_targets
                .clone()
                .unwrap_or_default()
                .is_empty(),
            "the pull plans over no targets, not over the stale list"
        );

        // The background settle path applies the same rule to the enumeration a
        // **background** project build published: an empty one replaces the held
        // list, and a publication that carries none leaves it alone.
        state.note_project_targets(Some(vec![stale.clone()]));
        state.note_project_targets(Some(Vec::new()));
        assert_eq!(
            state.project.project_targets,
            Some(Vec::new()),
            "an empty enumeration from a background publication also clears the held list"
        );
        state.note_project_targets(Some(vec![stale.clone()]));
        state.note_project_targets(None);
        assert_eq!(
            state.project.project_targets.as_deref(),
            Some([stale].as_slice()),
            "a publication that carries no enumeration leaves the held one alone"
        );
    }

    /// The receive deadline is the earlier of the two the loop can arm (issue
    /// a build tick is never parked behind a watcher debounce that is
    /// further out, a watcher flush is never postponed by a build, and with
    /// neither armed the loop is allowed to block.
    #[test]
    fn the_receive_deadline_picks_the_earlier_armed_deadline() {
        assert_eq!(
            receive_deadline(None, None, None, None, None),
            None,
            "with none armed the loop may block on the receiver"
        );
        assert_eq!(receive_deadline(Some(10), None, None, None, None), Some(10));
        assert_eq!(receive_deadline(None, Some(20), None, None, None), Some(20));
        assert_eq!(receive_deadline(None, None, Some(30), None, None), Some(30));
        assert_eq!(
            receive_deadline(Some(10), Some(20), None, None, None),
            Some(10),
            "the watcher flush is the earlier of the two and must win"
        );
        assert_eq!(
            receive_deadline(Some(40), Some(20), None, None, None),
            Some(20),
            "a build tick never waits behind a watcher deadline that is further out"
        );
        assert_eq!(
            receive_deadline(Some(40), Some(50), Some(20), None, None),
            Some(20),
            "a refresh response budget never holds the receive past the loop's own waits \
             ()"
        );
        assert_eq!(
            receive_deadline(Some(7), Some(7), Some(7), None, None),
            Some(7),
            "an exact tie is one wait, not three"
        );
        assert_eq!(
            receive_deadline(None, None, None, None, Some(4)),
            Some(4),
            "the background-preparation poll is a wait of its own ()"
        );
        assert_eq!(
            receive_deadline(None, Some(9), None, None, Some(4)),
            Some(4),
            "a background build's poll tick never waits behind a stepped build's tick"
        );
    }

    /// A build tick is armed for exactly as long as a build is in flight, and
    /// the interval is measured from the decision that armed it — not recomputed
    /// as `now + interval` on every decision.
    #[test]
    fn the_build_tick_is_armed_only_while_a_build_is_in_flight() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tick = 7u64;
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_build_tick(Duration::from_millis(tick));
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");

        // `new` starts the preload, so the first decision arms a tick within one
        // interval of now.
        assert!(state.project.host.build_in_flight());
        let before = state.now();
        let armed = state
            .build_deadline()
            .expect("a build in flight arms a tick");
        let after = state.now();
        assert!(
            armed >= before.saturating_add(tick),
            "the deadline is a full interval out: {armed} vs {before}"
        );
        assert!(
            armed <= after.saturating_add(tick),
            "and no further than one interval from the decision: {armed} vs {after}"
        );

        // A second decision reuses the armed deadline instead of sliding it
        // forward. That is what keeps watcher-only traffic from postponing the
        // tick forever.
        assert_eq!(
            state.build_deadline(),
            Some(armed),
            "a fresh decision keeps the deadline it already armed"
        );

        // A settled build has no tick to arm.
        while state.advance_project_build(&server) {}
        assert_eq!(state.build_deadline(), None, "no build in flight, no tick");

        // The next build arms a fresh one.
        state.project.host.begin_project_build();
        assert!(
            state.build_deadline().is_some(),
            "a build that starts after a settled one arms its own tick"
        );
    }

    /// One build tick advances the build by exactly one bounded batch, publishes
    /// nothing until the terminal step, and then publishes the whole new
    /// generation atomically.
    ///
    /// This is the shape a silent client's build takes: the loop runs one step
    /// per tick, every intermediate snapshot is `Building` over the previous
    /// complete table, and the switch happens on the terminal tick, in the one
    /// shared publication path. Mutation evidence: pointing the tick at the
    /// per-message bound (eight steps here) finishes the reload inside the first
    /// tick, and the intermediate `Building` assertions below fail.
    #[test]
    fn a_build_tick_publishes_only_at_its_terminal_step() {
        use crate::analysis::loader::BatchBudget;
        use crate::analysis::snapshot::LoadGeneration;

        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path().join("project");
        copy_fixture_project(&project);
        let index = project.join("entry/src/main/ets/pages/Index.ets");
        let extra = project.join("entry/src/main/ets/pages/Extra.ets");

        let config = ServerConfig::new(
            project.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        // One provider read per step, with a per-message bound the tick
        // deliberately does not use: a tick is one step, a message is eight.
        .with_step_budget(
            BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            },
            8,
        )
        .with_build_tick(Duration::from_millis(1));
        let (server, _client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");

        // Settle the preload so the test starts from a published generation.
        while state.advance_project_build(&server) {}
        assert_eq!(state.project.host.load_generation(), LoadGeneration::Ready);
        let published = state.project.host.snapshot();
        assert!(published.file_id_for_path(&index).is_some());
        assert!(
            published.file_id_for_path(&extra).is_none(),
            "the extra file does not exist yet"
        );

        // A file only the next build can see.
        std::fs::write(&extra, "export const extra = 1;\n").expect("write the extra file");
        state.observe_reload(&server);
        state.reload_project(&server).expect("the fixture reloads");
        assert!(
            state.project.host.build_in_flight(),
            "a one-batch tick cannot have finished the reload yet"
        );
        let rediscovered = state.project.host.revision();
        assert_eq!(
            state.project.current_revision.load(Ordering::Acquire),
            rediscovered,
            "the rediscovery published its revision before the build ran"
        );

        // Exactly one tick: still `Building`, and nothing the tick's batch
        // produced is in the served table.
        assert!(
            state.advance_project_build_tick(&server),
            "one bounded batch cannot finish a four-file reload"
        );
        assert_eq!(
            state.project.host.load_generation(),
            LoadGeneration::Building
        );
        assert_eq!(
            state.project.host.revision(),
            rediscovered,
            "a suspended tick publishes nothing, so it moves no revision"
        );
        assert_eq!(
            state.project.current_revision.load(Ordering::Acquire),
            rediscovered,
            "and the client-visible revision does not move either"
        );
        let mid = state.project.host.snapshot();
        assert!(
            mid.file_id_for_path(&extra).is_none(),
            "no half-built table: the tick's batch did not publish the new file"
        );
        assert!(
            mid.file_id_for_path(&index).is_some(),
            "the previous complete generation still serves"
        );
        assert!(
            mid.whole_project_refusal()
                .is_some_and(|reason| reason.contains("still being built")),
            "and the state says why a whole-project answer is withheld"
        );

        // Ticks to the terminal step: each one is one batch, and none of them
        // publishes.
        let mut ticks = 1;
        while state.advance_project_build_tick(&server) {
            ticks += 1;
            assert!(ticks < 1_000, "the tick must make progress");
            assert_eq!(
                state.project.host.load_generation(),
                LoadGeneration::Building,
                "every tick before the terminal one is still building"
            );
            assert!(
                state
                    .project
                    .host
                    .snapshot()
                    .file_id_for_path(&extra)
                    .is_none(),
                "and publishes nothing"
            );
        }
        assert!(ticks > 1, "the reload needed more than one tick");
        assert_eq!(
            state.project.host.load_generation(),
            LoadGeneration::Ready,
            "the terminal tick settles the generation"
        );
        let after = state.project.host.snapshot();
        assert!(
            after.file_id_for_path(&extra).is_some(),
            "and publishes the whole new table, the extra file included"
        );
        assert!(
            after.whole_project_answers_allowed(),
            "the switched generation is the complete one, not a prefix"
        );
        assert!(
            state.project.host.revision() != rediscovered,
            "the terminal publication moved the revision"
        );
        assert_eq!(
            state.project.current_revision.load(Ordering::Acquire),
            state.project.host.revision(),
            "with the client-visible revision in step"
        );
    }

    /// A client whose only traffic after `arkts/reloadProject` is watcher
    /// notifications still gets its reload answered.
    ///
    /// `workspace/didChangeWatchedFiles` is the one message the loop answers
    /// without ever reaching `handle_message`, so it is exactly the traffic that
    /// cannot advance a build through the per-message path. The build must still
    /// settle on the loop's own tick: without it, this wait reads no response
    /// and times out.
    #[test]
    fn watched_file_traffic_does_not_stall_a_silent_build() {
        use crate::analysis::loader::BatchBudget;

        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        )
        .with_step_budget(
            BatchBudget {
                files: 1,
                dirs: 1,
                bytes: 1,
            },
            1,
        )
        .with_build_tick(Duration::from_millis(1));
        let (server, client) = Connection::memory();
        let handle =
            std::thread::spawn(move || crate::server::run_connection(server.into_raw(), config));

        let params = lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: crate::text::path_to_uri(&fixture_project())
                    .parse()
                    .expect("workspace uri"),
                name: "fixture".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        };
        client
            .sender
            .send(request(1, "initialize", params))
            .expect("send initialize");
        assert!(
            receive_response(&client, 1).response_result.is_ok(),
            "the session starts"
        );
        client
            .sender
            .send(notify("initialized", lsp_types::InitializedParams {}))
            .expect("send initialized");

        // A reload the one-step bound cannot finish by itself: only the loop's
        // own tick can reach its terminal step from here.
        client
            .sender
            .send(request(2, RELOAD_PROJECT_METHOD, ()))
            .expect("send reload");
        // The only traffic after it is the watcher notification the loop handles
        // without reaching `handle_message`.
        for _ in 0..16 {
            client
                .sender
                .send(notify(
                    "workspace/didChangeWatchedFiles",
                    lsp_types::DidChangeWatchedFilesParams {
                        changes: vec![lsp_types::FileEvent {
                            uri: document_uri(),
                            typ: lsp_types::FileChangeType::CHANGED,
                        }],
                    },
                ))
                .expect("send watched-file change");
        }

        // Nothing else is coming: the response is owed by the tick.
        let reload = receive_response(&client, 2);
        let value = reload
            .response_result
            .expect("a silent reload is answered by the build tick");
        assert_eq!(
            value["complete"],
            serde_json::Value::Bool(true),
            "the reload published a complete generation: {value}"
        );

        client
            .sender
            .send(request(9, "shutdown", ()))
            .expect("send shutdown");
        let _ = receive_response(&client, 9);
        client.sender.send(notify("exit", ())).expect("send exit");
        let _ = handle.join();
    }

    /// The not-ready contract, capability by capability: a `Failed` generation
    /// refuses the whole-project candidate lists and keeps answering the
    /// position-local capabilities fail-closed.
    #[test]
    fn a_failed_generation_refuses_the_candidate_lists_only() {
        use crate::analysis::loader::LoadBudget;
        use crate::analysis::snapshot::LoadGeneration;
        use crate::resolution::sdk::SdkModel;

        let temp = tempfile::tempdir().expect("tempdir");
        let project = Arc::new(
            crate::project::model::ProjectModel::discover_with_error(&fixture_project())
                .expect("the fixture project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(&FsLoaderIo, temp.path().join("sdk")));
        let mut host = AnalysisHost::with_loader_io(project, sdk, Arc::new(FsLoaderIo))
            .with_load_budget(LoadBudget {
                max_files: 0,
                ..LoadBudget::default()
            });
        let load = host.preload_project();
        assert!(load.report.truncated, "a zero-file ceiling truncates");
        let snapshot = host.snapshot();
        assert_eq!(snapshot.load_generation(), LoadGeneration::Failed);

        let document = lsp_types::TextDocumentIdentifier {
            uri: document_uri(),
        };
        let position = lsp_types::Position {
            line: 0,
            character: 6,
        };
        let completion = compute_completion_prepared(
            &snapshot,
            &lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: document.clone(),
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            },
        )
        .expect_err("completion is a whole-project candidate list");
        assert_eq!(completion.code as i32, ErrorCode::RequestFailed as i32);
        assert!(
            completion.message.contains("partial one"),
            "{}",
            completion.message
        );

        let action = compute_code_actions_prepared(
            &snapshot,
            &lsp_types::CodeActionParams {
                text_document: document.clone(),
                range: lsp_types::Range {
                    start: position,
                    end: position,
                },
                context: lsp_types::CodeActionContext::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )
        .expect_err("the auto-import quickfix is a whole-project candidate list");
        assert_eq!(action.code as i32, ErrorCode::RequestFailed as i32);

        // Position-local capabilities are **not** refused: they fail closed,
        // which is the contract this crate pins.
        assert!(
            compute_definition_prepared(
                &snapshot,
                &lsp_types::GotoDefinitionParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: document,
                        position,
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .is_ok(),
            "definition stays fail-closed, never refused"
        );

        // `workspace/diagnostic` is the third whole-project answer, but it is
        // gated by a **different** mechanism and deliberately so: it does not
        // refuse, it reports its scope. Its completeness carries
        // `snapshot.project_inputs_complete()`, which a `Failed` generation
        // already makes false, so the pull answers a partial report whose
        // summary names the input table as the reason — and the per-file result
        // ids carry the completeness marker, so a stale partial report cannot
        // be answered `Unchanged` once the project becomes whole. That is the
        // right shape for a pull capability: the client asked for diagnostics,
        // not for a candidate list, and a project-wide refusal would withhold
        // the diagnostics of files that *were* read.
        //
        // The distinction is pinned rather than described, because it is the
        // one place the gate set is not uniform.
        assert!(
            !snapshot.project_inputs_complete(),
            "a Failed generation is never input-complete, which is what makes \
             the workspace pull report partial"
        );
    }

    /// The gate set, in one place: which whole-project capabilities refuse a
    /// not-ready generation and which do not.
    ///
    /// This test exists so the answer is not spread across prose. A capability
    /// that starts or stops refusing is a deliberate change and must show up
    /// here, where a reader comparing the two lists can see the whole surface
    /// at once.
    #[test]
    fn the_not_ready_gate_covers_exactly_the_candidate_lists() {
        // Refuse with `RequestFailed`: answers that are a **candidate set** over
        // the whole project, where a short list is indistinguishable from a
        // complete one to the client.
        let refuses = ["textDocument/completion", "textDocument/codeAction"];

        // Answer, with their own honesty mechanism:
        //
        // * position-local resolutions fail closed over an unpublished table
        //   (a cross-file target that was never published answers the in-file
        //   binding), so refusing them would also withdraw the in-file half;
        // * `rename` fails closed through its own, more specific feature error
        //   naming the table and the truncation;
        // * `workspace/diagnostic` reports its **scope** — a partial report
        //   whose summary names the input table — because withholding a pull
        //   the client explicitly asked for would drop the diagnostics of files
        //   that were read.
        let answers = [
            "textDocument/definition",
            "textDocument/references",
            "textDocument/hover",
            "textDocument/documentHighlight",
            "textDocument/signatureHelp",
            "textDocument/inlayHint",
            "inlayHint/resolve",
            "textDocument/rename",
            "workspace/diagnostic",
        ];

        // The two lists are the whole surface: every request-table method that
        // reads project-wide state appears in exactly one of them.
        for method in refuses.iter().chain(answers.iter()) {
            assert!(
                crate::server::catalog::markdown().contains(&format!("`{method}`")),
                "{method} must be a catalogued method, so this list cannot drift \
                 away from the served surface"
            );
        }
        assert!(
            !refuses.iter().any(|method| answers.contains(method)),
            "a capability cannot both refuse and answer"
        );
    }

    /// Read messages until a server->client `workspace/diagnostic/refresh`
    /// request arrives, and return its id **without answering it**. A foreign
    /// server request (a dynamic registration) or a trace is skipped — only the
    /// refresh under test is what the caller waits for.
    fn next_refresh_request_id(connection: &Connection) -> RequestId {
        let refresh_method = crate::server::refresh::DIAGNOSTIC_REFRESH_METHOD;
        loop {
            let message = connection
                .receiver
                .recv_timeout(MESSAGE_WAIT)
                .expect("a refresh request is sent for the commit");
            if let Message::Request(request) = message
                && request.method == refresh_method
            {
                return request.id;
            }
        }
    }

    /// Read messages until the refresh response-budget timeout trace arrives and
    /// return its text. Only the millisecond budget armed by
    /// [`TEST_REFRESH_BUDGET_METHOD`] lets a hermetic test watch this fire.
    fn next_refresh_timeout_trace(connection: &Connection) -> String {
        let refresh_method = crate::server::refresh::DIAGNOSTIC_REFRESH_METHOD;
        let deadline = std::time::Instant::now() + MESSAGE_WAIT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let message = connection
                .receiver
                .recv_timeout(left)
                .expect("the expired refresh budget is recorded within the read wait");
            if let Some(trace) = decode_log_message(&message)
                && trace.contains(refresh_method)
                && trace.contains("response budget")
            {
                return trace;
            }
        }
    }

    /// The loop's response-budget arm, end to end.
    ///
    /// The `server::refresh` unit tests pin the state machine over a hand-
    /// advanced clock, but the wiring that lets it fire without one — the receive
    /// deadline the scheduler arms, and the release the loop performs when it
    /// comes due — lives only in the running loop. This session arms a
    /// millisecond budget, commits, and never answers: the loop expires the
    /// budget, records the silence, frees the slot, and the **next** commit is
    /// asked again. A client that stops answering refreshes costs the session one
    /// trace, not the route and not a hang.
    ///
    /// Mutation evidence: with `take_refresh_timeout` removed from the loop, the
    /// armed request is never released and this test fails waiting for the trace;
    /// with the refresh budget dropped from `receive_deadline`, the loop blocks on
    /// an unbounded `recv` and the timeout never fires.
    #[test]
    fn an_unanswered_refresh_times_out_on_the_loop_clock_and_later_commits_are_asked_again() {
        const BUDGET_MS: u64 = 20;
        let (_temp, connection, handle) = start_session();

        // A client that declared `workspace.diagnostic.refreshSupport`.
        let params = lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities {
                workspace: Some(lsp_types::WorkspaceClientCapabilities {
                    diagnostic: Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..lsp_types::WorkspaceClientCapabilities::default()
                }),
                ..lsp_types::ClientCapabilities::default()
            },
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: crate::text::path_to_uri(&fixture_project())
                    .parse()
                    .expect("workspace uri"),
                name: "fixture".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        };
        connection
            .sender
            .send(request(1, "initialize", params))
            .expect("send initialize");
        assert!(
            receive_response(&connection, 1).response_result.is_ok(),
            "the session starts"
        );
        connection
            .sender
            .send(notify("initialized", lsp_types::InitializedParams {}))
            .expect("send initialized");

        // Replace the 30 s production budget with one the loop can expire. The
        // acknowledgement is the synchronisation point: the budget is armed
        // before the commit that arms the request the budget will expire.
        connection
            .sender
            .send(request(
                2,
                TEST_REFRESH_BUDGET_METHOD,
                serde_json::json!({ "budgetMillis": BUDGET_MS }),
            ))
            .expect("arm the refresh budget");
        assert!(
            receive_response(&connection, 2).response_result.is_ok(),
            "the budget is acknowledged before the commit"
        );

        // A published input commit earns exactly one refresh request — unanswered.
        connection
            .sender
            .send(notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: document_uri(),
                        language_id: "arkts".to_string(),
                        version: 1,
                        text: std::fs::read_to_string(fixture_document()).expect("fixture text"),
                    },
                },
            ))
            .expect("send didOpen");
        let asked = next_refresh_request_id(&connection);

        // The client never answers. The loop's own clock expires the armed
        // budget: the silence is recorded and the slot is freed.
        let record = next_refresh_timeout_trace(&connection);
        assert!(
            record.contains("did not answer"),
            "the trace says the client gave no answer: {record}"
        );

        // The freed slot serves the next commit — a recorded timeout costs a log
        // line, not the route.
        let text = std::fs::read_to_string(fixture_document()).expect("fixture text");
        connection
            .sender
            .send(notify(
                "textDocument/didChange",
                lsp_types::DidChangeTextDocumentParams {
                    text_document: lsp_types::VersionedTextDocumentIdentifier {
                        uri: document_uri(),
                        version: 2,
                    },
                    content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: format!("{text}\nconst timedOut = 1;\n"),
                    }],
                },
            ))
            .expect("send didChange");
        let reasked = next_refresh_request_id(&connection);
        assert_ne!(
            asked, reasked,
            "the next commit earns a fresh request, not the one that timed out"
        );

        shutdown(&connection, handle);
    }

    // --------------------------------------- bounded priority pool

    /// A **finished answer** whose read set is unchanged is served after an
    /// unrelated edit — the refinement exists for, pinned through
    /// the executor rather than only through the freshness verdict.
    ///
    /// The compute reads one document; the edit lands on another. The client's
    /// published revision moves (so a revision-only guard would refuse), and the
    /// answer goes out because the inputs it read did not move.
    #[test]
    fn an_unrelated_edit_does_not_refuse_a_finished_answer() {
        let mut host = AnalysisHost::new(
            Arc::new(crate::project::model::ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/guard/dependencies"),
                workspace_uri: "file:///guard/dependencies".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: crate::project::SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "guard-dependencies".to_string(),
            }),
            Arc::new(SdkModel::empty()),
        );
        host.open(Document::from_lsp(
            "file:///guard/dependencies/anchor.ets",
            "arkts",
            1,
            "export const anchor = 1;\n",
        ));
        host.open(Document::from_lsp(
            "file:///guard/dependencies/other.ets",
            "arkts",
            1,
            "export const other = 1;\n",
        ));
        let snapshot = host.snapshot();

        // The unrelated document is edited through the same overlay path a
        // `didChange` takes.
        host.change(
            "file:///guard/dependencies/other.ets",
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "export const other = 2;\n".to_string(),
            }],
        )
        .expect("the unrelated document is open");
        assert_ne!(host.revision(), snapshot.revision);

        let revision = AtomicU64::new(host.revision());
        let cancels = Cancellation::new();
        let response = pooled_response(
            &snapshot,
            &revision,
            &cancels,
            RequestId::from("unrelated-edit".to_string()),
            (),
            anchor_read_probe,
        );
        assert!(
            response.response_result.is_ok(),
            "an edit outside the read set does not refuse the answer: {response:?}"
        );
    }

    /// The mirror image: the same executor refuses the answer when the document
    /// it read is the one that changed.
    #[test]
    fn an_edit_to_a_read_input_refuses_the_finished_answer() {
        let mut host = AnalysisHost::new(
            Arc::new(crate::project::model::ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/guard/dependencies"),
                workspace_uri: "file:///guard/dependencies".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: crate::project::SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "guard-dependencies".to_string(),
            }),
            Arc::new(SdkModel::empty()),
        );
        host.open(Document::from_lsp(
            "file:///guard/dependencies/anchor.ets",
            "arkts",
            1,
            "export const anchor = 1;\n",
        ));
        let snapshot = host.snapshot();
        host.change(
            "file:///guard/dependencies/anchor.ets",
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "export const anchor = 2;\n".to_string(),
            }],
        )
        .expect("the anchor document is open");

        let revision = AtomicU64::new(host.revision());
        let cancels = Cancellation::new();
        let response = pooled_response(
            &snapshot,
            &revision,
            &cancels,
            RequestId::from("read-edit".to_string()),
            (),
            anchor_read_probe,
        );
        let error = response
            .response_result
            .expect_err("an edit to a read input refuses the answer");
        assert_eq!(error.code, ErrorCode::ContentModified as i32, "{error:?}");
    }

    /// The compute the two tests above run: it reads one document through the
    /// query parse entry, so its read set is exactly that path.
    fn anchor_read_probe(snapshot: &AnalysisSnapshot, _params: &()) -> bool {
        snapshot
            .parse_uri("file:///guard/dependencies/anchor.ets")
            .is_some()
    }

    /// A request the queue budget evicts before a worker runs it is answered
    /// **once**, `ServerCancelled`, and its cancellation entry is closed — the
    /// terminal-state half of the bounded queue.
    ///
    /// The worker is held inside a job of its own, so both dispatched requests
    /// can only queue; with one interactive slot, the second request's enqueue
    /// evicts the first.
    #[test]
    fn an_evicted_request_is_answered_server_cancelled_exactly_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 1,
            background: 2,
            background_quota: 3,
        });
        // Hold the one worker, so a dispatched request can only queue.
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let started = Arc::new(AtomicU64::new(0));
        let started_flag = Arc::clone(&started);
        pool.spawn(
            JobClass::Interactive,
            move || {
                started_flag.store(1, Ordering::Release);
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("the pool accepts the holder");
        let deadline = std::time::Instant::now() + MESSAGE_WAIT;
        while started.load(Ordering::Acquire) == 0 {
            assert!(std::time::Instant::now() < deadline, "the worker started");
            std::thread::yield_now();
        }

        let cancels = Cancellation::new();
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let handler = handlers
            .into_iter()
            .find(|handler| handler.method() == "textDocument/definition")
            .expect("the definition capability is in the table");
        let definition = |id: i32| {
            Request::new(
                RequestId::from(id),
                "textDocument/definition".to_string(),
                lsp_types::GotoDefinitionParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: lsp_types::TextDocumentIdentifier {
                            uri: document_uri(),
                        },
                        position: lsp_types::Position {
                            line: 0,
                            character: 6,
                        },
                    },
                    work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                    partial_result_params: lsp_types::PartialResultParams::default(),
                },
            )
        };

        // The requests must reach the pool, not defer on a preparation: drive
        // the initialize preload to its terminal step first.
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(
            state.project.host.project_inputs_complete(),
            "the fixture's preload proves the table, so the requests need no preparation"
        );
        // Request 5 fills the one interactive slot; request 6 evicts it.
        for id in [5, 6] {
            let mut claim = Some(AnswerClaim::new(&cancels, &RequestId::from(id)));
            let mut ctx = RequestContext {
                connection: &server,
                state: &mut state,
                cancels: &cancels,
                pool: &pool,
                claim: &mut claim,
            };
            assert!(
                !handler
                    .handle(&mut ctx, definition(id))
                    .expect("dispatching a request does not end the session"),
                "the session keeps running"
            );
        }

        let message = client
            .receiver
            .recv_timeout(MESSAGE_WAIT)
            .expect("the evicted request is answered");
        let Message::Response(response) = message else {
            panic!("expected a response, got {message:?}");
        };
        assert_eq!(
            response.id,
            RequestId::from(5),
            "the oldest queued request is the one the budget evicts"
        );
        let error = response
            .response_result
            .expect_err("an evicted request is refused, never answered from a partial compute");
        assert_eq!(error.code, ErrorCode::ServerCancelled as i32, "{error:?}");
        assert!(
            cancels.token(&RequestId::from(5)).is_none(),
            "the eviction closed the request's cancellation entry exactly once"
        );
        assert!(
            cancels.token(&RequestId::from(6)).is_some(),
            "the request that is still queued keeps its entry"
        );
        assert!(
            client.receiver.try_recv().is_err(),
            "the evicted request is answered exactly once"
        );

        drop(hold_tx);
    }

    /// A `$/cancelRequest` that names a **queued** request answers it
    /// `RequestCanceled` once, closes its entry, frees its queue slot, and
    /// leaves any later request free to use that slot.
    ///
    /// This is the scheduler half of cancellation: before the request reaches
    /// this branch, the pool removes the job by the key its cancellation entry
    /// carries. The negative control is the eviction test above — there, the
    /// same slot is released by capacity and answered `ServerCancelled`; the
    /// client-asked path must not be reported as a server drop.
    #[test]
    fn a_cancel_request_for_a_queued_request_answers_request_canceled_and_frees_its_slot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = ServerConfig::new(
            fixture_project(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, client) = Connection::memory();
        let mut state = ServerState::new(
            &config,
            configured_scope(&config),
            Arc::new(FsLoaderIo),
            &server,
            WatchPolicy::default(),
            WatcherRegistration::for_client(&lsp_types::ClientCapabilities::default()),
            &lsp_types::ClientCapabilities::default(),
        )
        .expect("the fixture project loads");
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 2,
            background: 2,
            background_quota: 3,
        });
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
        pool.spawn(
            JobClass::Interactive,
            move || {
                let _ = holding_tx.send(());
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("the pool accepts the holder");
        holding_rx
            .recv_timeout(MESSAGE_WAIT)
            .expect("the worker is inside the holder");

        let cancels = Cancellation::new();
        let handlers = handler_table(lsp_types::MarkupKind::Markdown, CheckProfile::Full);
        let handler = handlers
            .iter()
            .find(|handler| handler.method() == "textDocument/definition")
            .expect("the definition capability is in the table");
        let definition = |id: i32| {
            Request::new(
                RequestId::from(id),
                "textDocument/definition".to_string(),
                lsp_types::GotoDefinitionParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: lsp_types::TextDocumentIdentifier {
                            uri: document_uri(),
                        },
                        position: lsp_types::Position {
                            line: 0,
                            character: 6,
                        },
                    },
                    work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                    partial_result_params: lsp_types::PartialResultParams::default(),
                },
            )
        };
        while state.project.host.build_in_flight() {
            state.advance_project_build(&server);
        }
        assert!(
            state.project.host.project_inputs_complete(),
            "the fixture's preload proves the table, so the request reaches the pool"
        );

        let mut claim = Some(AnswerClaim::new(&cancels, &RequestId::from(5)));
        let mut ctx = RequestContext {
            connection: &server,
            state: &mut state,
            cancels: &cancels,
            pool: &pool,
            claim: &mut claim,
        };
        assert!(
            !handler
                .handle(&mut ctx, definition(5))
                .expect("dispatching the request does not end the session"),
            "the session keeps running"
        );
        assert_eq!(pool.queued(), 1, "the request waits behind the holder");

        let mut no_claim = None;
        // The state owner must serve the control message while every worker is
        // held; the duration is a failure detector, not a latency budget.
        let cancel_started = std::time::Instant::now();
        handle_message(
            &server,
            &mut state,
            &cancels,
            &pool,
            &handlers,
            Message::Notification(lsp_server::Notification::new(
                "$/cancelRequest".to_string(),
                lsp_types::CancelParams {
                    id: lsp_types::NumberOrString::Number(5),
                },
            )),
            &mut no_claim,
        )
        .expect("a cancellation notification does not end the session");
        assert!(
            cancel_started.elapsed() < MESSAGE_WAIT,
            "the state owner served the cancellation while every worker was held"
        );

        let message = client
            .receiver
            .recv_timeout(MESSAGE_WAIT)
            .expect("the cancelled request is answered at the cancellation");
        let Message::Response(response) = message else {
            panic!("expected a response, got {message:?}");
        };
        assert_eq!(response.id, RequestId::from(5));
        let error = response
            .response_result
            .expect_err("a cancelled request is refused, never answered from a partial compute");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
        assert_eq!(
            pool.queued(),
            0,
            "the cancellation freed the interactive slot"
        );
        assert_eq!(pool.cancelled_before_start(), 1);
        assert!(
            cancels.token(&RequestId::from(5)).is_none(),
            "the cancellation closed the request's entry exactly once"
        );
        assert!(
            client.receiver.try_recv().is_err(),
            "the cancelled request is answered exactly once"
        );

        // The freed slot is reusable: a later request is accepted and, once
        // the worker is released, answers normally. A cancellation that left
        // the slot occupied would make this second request evict or wait.
        let mut claim = Some(AnswerClaim::new(&cancels, &RequestId::from(6)));
        let mut ctx = RequestContext {
            connection: &server,
            state: &mut state,
            cancels: &cancels,
            pool: &pool,
            claim: &mut claim,
        };
        assert!(
            !handler
                .handle(&mut ctx, definition(6))
                .expect("dispatching the second request does not end the session"),
            "the session keeps running"
        );
        assert_eq!(
            pool.queued(),
            1,
            "the second request uses the slot the cancellation freed"
        );
        drop(hold_tx);
        let message = client
            .receiver
            .recv_timeout(MESSAGE_WAIT)
            .expect("the second request is answered after the worker is released");
        let Message::Response(response) = message else {
            panic!("expected a response, got {message:?}");
        };
        assert_eq!(response.id, RequestId::from(6));
        assert!(
            response.response_result.is_ok(),
            "the second request is answered, not refused: {response:?}"
        );
    }

    #[test]
    fn a_cancelled_workspace_symbol_request_is_answered_canceled() {
        let cancels = Cancellation::new();
        let id = RequestId::from(41);
        cancels.start(&id);
        cancels.cancel(&id);
        let project = Arc::new(crate::project::model::ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/cancelled"),
            workspace_uri: "file:///cancelled".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "cancelled".to_string(),
        });
        let snapshot = AnalysisSnapshot::new(
            project,
            Arc::new(SdkModel::empty()),
            crate::analysis::snapshot::SnapshotInputs::default(),
            crate::analysis::snapshot::SnapshotIdentity {
                revision: 1,
                session: 0,
            },
            crate::analysis::snapshot::InputObservation::default(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        );
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let response = workspace_symbol_response(
            &snapshot,
            &AtomicU64::new(1),
            &cancels,
            id,
            &lsp_types::WorkspaceSymbolParams::default(),
            false,
            &sender.into(),
        );
        let error = response
            .response_result
            .expect_err("a cancelled workspace symbol request is refused");
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32, "{error:?}");
    }
}
