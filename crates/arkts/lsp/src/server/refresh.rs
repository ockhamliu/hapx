//! The coalesced `workspace/diagnostic/refresh` sender.
//!
//! Workspace diagnostics are **pulled**: the client asks and the server answers
//! from the published snapshot (see [`crate::features::diagnostics`] and the
//! `workspace/diagnostic` handler in [`super::dispatch`]). An input commit — a
//! document edit, a watched-file batch, a reload — moves the snapshot, and the
//! standard protocol answer is the server-to-client
//! `workspace/diagnostic/refresh`: exactly one coalesced request per commit
//! that **moved the published revision**, sent only to clients that declared
//! `workspace.diagnostic.refreshSupport`.
//!
//! # Only a revision-moving commit asks
//!
//! A commit that reaches the funnel without moving the revision — the terminal
//! publication of a reload whose rediscovery already moved it and whose build
//! found nothing further — publishes the snapshot the client already holds, so a
//! refresh would ask it to re-pull a report that cannot have changed. It is
//! recorded (as an input commit of its route, and in the `no_revision_change`
//! counter) and asks for nothing: no slot, no follow-up. Every
//! commit that did move the revision keeps its request.
//!
//! # One request in flight, commits coalesce into it
//!
//! The request is global ("re-pull everything") and an answering client re-pulls
//! before responding, so a healthy response can take a whole workspace pull. A
//! second request beside an unanswered one carries no new information. The
//! scheduler therefore keeps **at most one** request in flight; every commit
//! arriving while it is unanswered sets a single `due` mark, and exactly one
//! follow-up is taken when the slot frees — on the response, on a cancellation,
//! or when the response budget expires. A storm of watcher batches and edits
//! behind one unanswered request is one refresh, and a batch of N files is one
//! commit and so one refresh
//! ([`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes)).
//!
//! # Failure is recorded, never service-damaging
//!
//! An error response becomes a bounded session trace line and settles the
//! slot like an answer (a due follow-up is still owed). A request the client
//! never answers is released by the [`REFRESH_RESPONSE_BUDGET`] deadline the
//! loop owns, recorded the same way, and later commits still earn refreshes. A
//! `$/cancelRequest` naming the pending request settles it as deliberate client
//! abstention; a late or duplicate response for an id no longer pending is
//! ignored. Nothing blocks the state owner: the request is fire-and-forget on
//! the session sender, tracked like
//! [`WatcherRegistration`](super::WatcherRegistration).
//!
//! # Shutdown drains the slot
//!
//! [`begin_shutdown`](DiagnosticRefresh::begin_shutdown) closes the sender and
//! drops the pending request and the due mark: after `shutdown` the server starts
//! no new requests, and the session retains no unanswered request of its own.
//!
//! # Ordering: only ever *after* the commit
//!
//! [`note_input_commit`](DiagnosticRefresh::note_input_commit) runs after the
//! host transaction was published and the client-visible revision moved
//! ([`ServerState::publish_revision`]), so a client that answers the refresh with
//! a pull can never be asked to re-pull a snapshot that is not yet visible. A
//! failed commit (a contained panic before publication, a refused oversized
//! text, a dropped notification) publishes nothing and schedules nothing.
//!
//! # Observability, off by default
//!
//! Every commit reaches the funnel with a [`RefreshSource`] naming the route that
//! published it, and the scheduler keeps a **bounded** account: one counter per
//! source, the commit↔request association, the commits that moved no revision,
//! the requests taken and how they settled, and the diagnostic pulls answered.
//! The account is a fixed number of counters — nothing grows with the session and
//! nothing is logged per commit.
//!
//! [`DiagnosticRefresh::observation`] reads it, and the session reports it on the
//! runtime-observability cadence it already owns: the observation rides the
//! memory-statistics opt-in (–), so a session that asked for no
//! level emits nothing.
//!
//! The state machine is pure over the injected [`WatchTick`]: no wall clock is
//! read here, every branch has a unit test with a hand-advanced clock, and the
//! protocol tests live in `tests/protocol/diagnostic_refresh.rs`.

use lsp_server::{Request, RequestId, Response};

use super::watcher::WatchTick;

/// The server-to-client refresh request defined by LSP 3.17.
pub(crate) const DIAGNOSTIC_REFRESH_METHOD: &str = "workspace/diagnostic/refresh";

/// The reserved request-id prefix. Ids are `arkts-diagnostic-refresh-<n>` with
/// a per-session counter, so a response can only ever settle the request it
/// answers: after a timeout releases the slot, the late answer to the old id
/// is a different id and is ignored rather than silently settling the request
/// that replaced it. String ids cannot collide with a client's numeric ones,
/// the same convention the dynamic watcher registration uses.
const REFRESH_REQUEST_PREFIX: &str = "arkts-diagnostic-refresh";

/// How long a refresh request may hold the one in-flight slot before the loop
/// releases it and records the silence.
///
/// Generous on purpose: an answering client typically re-pulls before it
/// responds, and a workspace pull over a large project is the slowest answer
/// this server makes. A budget far above that keeps a healthy client from ever
/// seeing two refresh requests for one commit; a client that never answers
/// costs the session one recorded trace and a freed slot, not the service.
const REFRESH_RESPONSE_BUDGET: WatchTick = 30_000;

/// Whether the client advertised `workspace.diagnostic.refreshSupport`.
///
/// Only an explicit `true` opens the gate: a missing capability, a missing
/// `workspace`/`diagnostic` object, an explicit `false`, and a client that
/// does not speak the capability at all all answer `false`, and such a session
/// is never sent a request it would reject with `MethodNotFound`.
pub(crate) fn wants_diagnostic_refresh(capabilities: &lsp_types::ClientCapabilities) -> bool {
    capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.diagnostic.as_ref())
        .and_then(|diagnostic| diagnostic.refresh_support)
        .unwrap_or(false)
}

/// Which route published an atomic input commit.
///
/// `ServerState::publish_input_commit` is the single funnel every commit passes
/// through; this names the route that reached it, so a session can report
/// **why** it asked the client to re-pull rather than only that it did. The
/// variants are exactly the routes the funnel's contract lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum RefreshSource {
    /// A document overlay edit: `textDocument/didOpen`, an applied
    /// `didChange`, a `didSave` that republished an overlay, or a `didClose`
    /// that dropped one.
    DocumentEdit,
    /// One `workspace/didChangeWatchedFiles` batch, applied as one atomic
    /// transaction however many files it named.
    WatcherBatch,
    /// The watcher policy's degradation transition: the events it refused are a
    /// hole in the file table, so the project is marked incomplete.
    WatcherDegradation,
    /// `arkts/reloadProject`'s rediscovery publication, which moves the
    /// client-visible revision before its build runs.
    ReloadRediscovery,
    /// The terminal publication of a build a reload was waiting on.
    BuildPublication,
}

impl RefreshSource {
    /// Every source, in report order: `ALL[i]` is the source whose counter
    /// lives at index `i`.
    pub(crate) const ALL: [RefreshSource; 5] = [
        RefreshSource::DocumentEdit,
        RefreshSource::WatcherBatch,
        RefreshSource::WatcherDegradation,
        RefreshSource::ReloadRediscovery,
        RefreshSource::BuildPublication,
    ];

    /// How many sources there are: the per-source array's fixed length.
    pub(crate) const COUNT: usize = RefreshSource::ALL.len();

    /// The fixed label the observation line reports.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            RefreshSource::DocumentEdit => "document_edit",
            RefreshSource::WatcherBatch => "watcher_batch",
            RefreshSource::WatcherDegradation => "watcher_degradation",
            RefreshSource::ReloadRediscovery => "reload_rediscovery",
            RefreshSource::BuildPublication => "build_publication",
        }
    }

    /// This source's slot in the observation's per-source array.
    const fn index(self) -> usize {
        self as usize
    }
}

/// Which diagnostic entry point a client pulled.
///
/// Counting the pulls a session answers is what makes its refresh requests
/// readable as an association: a session whose pulls climb while its commits and
/// refresh requests stay flat is a client re-pulling on its own cadence, not a
/// server refresh loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum DiagnosticsPull {
    /// `textDocument/diagnostic`.
    Document,
    /// `workspace/diagnostic`.
    Workspace,
}

/// The bounded refresh-reason account one session keeps.
///
/// Fixed size: one counter per [`RefreshSource`], the commit↔request
/// association, the commits that moved no published revision, the requests the
/// scheduler sent and how they left the slot, the diagnostic pulls the session
/// answered, and the most recent commit's source. Nothing here grows with the
/// session, nothing is a log, and [`summary`](Self::summary) is the only
/// rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefreshObservation {
    /// Published commits per [`RefreshSource`], indexed by `RefreshSource::index`.
    commits: [u64; RefreshSource::COUNT],
    /// Commits that took the free slot and became a request now.
    immediate: u64,
    /// Commits that arrived while a request was in flight and coalesced into
    /// the single follow-up that request owes.
    coalesced: u64,
    /// Commits that **moved** the published revision and asked for nothing
    /// because the session sends no refresh (the client declared no support, or
    /// the session is shutting down).
    ///
    /// A commit that moved no revision is counted by
    /// [`no_change`](Self::no_change) instead and is never withheld (issue
    withheld: u64,
    /// Commits whose publication did not move the host revision: the route
    /// reached the funnel without an effective change.
    no_change: u64,
    /// Refresh requests the scheduler took — one per send, follow-ups included.
    requests: u64,
    /// Requests released by an answer, a cancellation or an expired budget.
    settled: u64,
    /// Requests dropped by [`DiagnosticRefresh::begin_shutdown`] rather than
    /// settled.
    abandoned: u64,
    /// `textDocument/diagnostic` pulls the session received.
    document_pulls: u64,
    /// `workspace/diagnostic` pulls the session received.
    workspace_pulls: u64,
    /// The source of the most recent commit, or `None` before the first one.
    last: Option<RefreshSource>,
}

impl Default for RefreshObservation {
    fn default() -> RefreshObservation {
        RefreshObservation {
            commits: [0; RefreshSource::COUNT],
            immediate: 0,
            coalesced: 0,
            withheld: 0,
            no_change: 0,
            requests: 0,
            settled: 0,
            abandoned: 0,
            document_pulls: 0,
            workspace_pulls: 0,
            last: None,
        }
    }
}

impl RefreshObservation {
    /// Record one published commit from `source`.
    fn record_commit(&mut self, source: RefreshSource, effective: bool) {
        let slot = source.index();
        self.commits[slot] = self.commits[slot].saturating_add(1);
        self.last = Some(source);
        if !effective {
            self.no_change = self.no_change.saturating_add(1);
        }
    }

    /// Record one diagnostic pull from the client.
    fn record_pull(&mut self, pull: DiagnosticsPull) {
        match pull {
            DiagnosticsPull::Document => {
                self.document_pulls = self.document_pulls.saturating_add(1);
            }
            DiagnosticsPull::Workspace => {
                self.workspace_pulls = self.workspace_pulls.saturating_add(1);
            }
        }
    }

    /// One bounded line: the association, then every source's count. The shape
    /// is fixed, so a reader can diff two lines, and the length is bounded by
    /// the counter count rather than by the session's history.
    pub(crate) fn summary(&self) -> String {
        let sources = RefreshSource::ALL
            .iter()
            .map(|source| format!("{}={}", source.name(), self.commits[source.index()]))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "workspace/diagnostic/refresh observation (): refresh requests={} settled={} \
             abandoned={}; input commits={} immediate={} coalesced={} withheld={} \
             no_revision_change={}; diagnostic pulls={} (document={} workspace={}); last_commit={}; \
             by source: {sources}",
            self.requests,
            self.settled,
            self.abandoned,
            self.total_commits(),
            self.immediate,
            self.coalesced,
            self.withheld,
            self.no_change,
            self.pulls(),
            self.document_pulls,
            self.workspace_pulls,
            self.last.map_or("none", RefreshSource::name),
        )
    }

    /// Every commit recorded, however it was answered.
    fn total_commits(&self) -> u64 {
        self.commits
            .iter()
            .fold(0u64, |total, count| total.saturating_add(*count))
    }

    /// Every diagnostic pull recorded.
    fn pulls(&self) -> u64 {
        self.document_pulls.saturating_add(self.workspace_pulls)
    }
}

/// The read surface the tests and the session's report use. Kept out of the
/// production impl so an accessor no caller reads cannot be dead code.
#[cfg(test)]
impl RefreshObservation {
    /// The published commits recorded for `source`.
    pub(crate) fn commits(&self, source: RefreshSource) -> u64 {
        self.commits[source.index()]
    }

    /// Commits that took the free slot.
    pub(crate) fn immediate(&self) -> u64 {
        self.immediate
    }

    /// Commits that coalesced behind the one in flight.
    pub(crate) fn coalesced(&self) -> u64 {
        self.coalesced
    }

    /// Commits that asked for nothing.
    pub(crate) fn withheld(&self) -> u64 {
        self.withheld
    }

    /// Commits that moved no published revision.
    pub(crate) fn no_change(&self) -> u64 {
        self.no_change
    }

    /// Refresh requests taken.
    pub(crate) fn requests(&self) -> u64 {
        self.requests
    }

    /// Requests settled by an answer, a cancellation or a timeout.
    pub(crate) fn settled(&self) -> u64 {
        self.settled
    }

    /// Requests dropped by shutdown.
    pub(crate) fn abandoned(&self) -> u64 {
        self.abandoned
    }

    /// The pulls recorded for one entry point.
    pub(crate) fn pulls_by(&self, pull: DiagnosticsPull) -> u64 {
        match pull {
            DiagnosticsPull::Document => self.document_pulls,
            DiagnosticsPull::Workspace => self.workspace_pulls,
        }
    }

    /// The source of the most recent commit.
    pub(crate) fn last_source(&self) -> Option<RefreshSource> {
        self.last
    }

    /// Total commits, exposed beside the per-source accessor.
    pub(crate) fn total(&self) -> u64 {
        self.total_commits()
    }
}

/// What the dispatcher does when a refresh observation settles the slot.
pub(crate) enum RefreshSettled {
    /// The observation is not ours: a foreign id, a duplicate answer, a late
    /// answer after a timeout or a cancel.
    Ignored,
    /// The pending request is settled. When a commit arrived while it was in
    /// flight, exactly one coalesced follow-up is owed.
    Settled { follow_up: Option<Request> },
    /// The request failed — an error response or an expired budget — and the
    /// session records it with the named trace before the slot is usable
    /// again. A due commit is followed up like any settlement.
    Failed {
        record: String,
        follow_up: Option<Request>,
    },
}

/// The one in-flight refresh request and its slot.
struct PendingRefresh {
    id: RequestId,
    sent_at: WatchTick,
}

/// The coalescing refresh scheduler for one session.
///
/// Pure state over injected ticks and observed responses, shaped after
/// [`WatcherRegistration`](super::WatcherRegistration): this module decides,
/// the dispatcher sends and traces.
pub(crate) struct DiagnosticRefresh {
    /// The client capability gate. `false` for the whole session: a client
    /// that declared nothing is never asked.
    supported: bool,
    /// [`begin_shutdown`](Self::begin_shutdown) has run: no request is taken,
    /// nothing is owed.
    closed: bool,
    /// The response budget. Production sessions use
    /// [`REFRESH_RESPONSE_BUDGET`]; only the test build replaces it, so a
    /// protocol test can watch a timeout fire without sleeping for 30 seconds.
    budget: WatchTick,
    /// Monotonic per-session counter behind the reserved id prefix.
    sequence: u64,
    pending: Option<PendingRefresh>,
    /// A commit arrived while [`pending`](Self::pending) was unanswered; one
    /// coalesced follow-up is owed when the slot frees.
    due: bool,
    /// The bounded refresh-reason account: what committed, how it
    /// was answered, and what the client pulled. Fixed size, never a log.
    observation: RefreshObservation,
}

impl DiagnosticRefresh {
    /// The scheduler a client with these capabilities earns.
    pub(crate) fn for_client(capabilities: &lsp_types::ClientCapabilities) -> DiagnosticRefresh {
        DiagnosticRefresh {
            supported: wants_diagnostic_refresh(capabilities),
            closed: false,
            budget: REFRESH_RESPONSE_BUDGET,
            sequence: 0,
            pending: None,
            due: false,
            observation: RefreshObservation::default(),
        }
    }

    /// A **published** atomic input commit just became snapshot-visible.
    ///
    /// `source` is the route that published it and `effective` says whether the
    /// publication moved the host revision; both are recorded in the bounded
    /// [`observation`](Self::observation).
    ///
    /// A commit that moved **no** revision asks for nothing: the
    /// client-visible snapshot is the one it already holds, so a
    /// `workspace/diagnostic/refresh` would tell the client to re-pull a report
    /// that cannot have changed. The commit is still counted — as an input
    /// commit from its route, and in `no_revision_change` — and it neither takes
    /// the free slot nor coalesces into the one in flight, so it cannot make the
    /// session ask twice for one visible change.
    ///
    /// Returns the refresh request to send when the commit moved the revision
    /// and none is in flight; otherwise the commit is answered with nothing —
    /// by this rule, by the capability gate, or by shutdown. A commit that moved
    /// the revision while one is in flight coalesces into the single follow-up
    /// that request owes.
    pub(crate) fn note_input_commit(
        &mut self,
        source: RefreshSource,
        effective: bool,
        now: WatchTick,
    ) -> Option<Request> {
        self.observation.record_commit(source, effective);
        if !effective {
            return None;
        }
        if !self.supported || self.closed {
            self.observation.withheld = self.observation.withheld.saturating_add(1);
            return None;
        }
        if self.pending.is_some() {
            self.observation.coalesced = self.observation.coalesced.saturating_add(1);
            self.due = true;
            return None;
        }
        self.observation.immediate = self.observation.immediate.saturating_add(1);
        Some(self.take_request(now))
    }

    /// One diagnostic pull arrived from the client.
    ///
    /// Counted at the session boundary so the observation can relate the pulls
    /// a client sent to the refreshes the server asked for; it decides nothing.
    pub(crate) fn note_diagnostic_pull(&mut self, pull: DiagnosticsPull) {
        self.observation.record_pull(pull);
    }

    /// The bounded refresh-reason account this session has built.
    ///
    /// Reading it decides nothing and is O(1); the session reports it only
    /// while it opted into runtime observation (see the module docs).
    pub(crate) fn observation(&self) -> RefreshObservation {
        self.observation
    }

    /// Fold in a response.
    ///
    /// A response for the pending id settles it — success silently, an error
    /// with one recorded trace. Anything else (another request's answer, a
    /// duplicate, a late answer after a timeout or cancel released the slot)
    /// is ignored.
    pub(crate) fn observe(&mut self, response: &Response, now: WatchTick) -> RefreshSettled {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.id != response.id)
        {
            return RefreshSettled::Ignored;
        }
        let follow_up = self.settle(now);
        match &response.response_result {
            Ok(_) => RefreshSettled::Settled { follow_up },
            Err(error) => RefreshSettled::Failed {
                record: format!(
                    "the client answered {DIAGNOSTIC_REFRESH_METHOD} with an error ({}): the \
                     request is dropped, the session keeps serving, and later input commits are \
                     still asked to refresh",
                    error.message
                ),
                follow_up,
            },
        }
    }

    /// Fold in a `$/cancelRequest`.
    ///
    /// A cancellation naming the pending refresh is the client abstaining on
    /// purpose: the slot settles with no record (nothing failed), and a due
    /// commit is followed up like any settlement. Any other id belongs to the
    /// request-cancellation registry, not here.
    pub(crate) fn observe_cancel(&mut self, id: &RequestId, now: WatchTick) -> RefreshSettled {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| &pending.id != id)
        {
            return RefreshSettled::Ignored;
        }
        RefreshSettled::Settled {
            follow_up: self.settle(now),
        }
    }

    /// The tick the pending request's response budget expires, if one is armed.
    ///
    /// A closed session or an empty slot never arms the loop's wait.
    pub(crate) fn deadline(&self) -> Option<WatchTick> {
        if self.closed {
            return None;
        }
        self.pending
            .as_ref()
            .map(|pending| pending.sent_at.saturating_add(self.budget))
    }

    /// Whether the pending request has outlived its budget.
    pub(crate) fn is_due(&self, now: WatchTick) -> bool {
        self.deadline().is_some_and(|deadline| now >= deadline)
    }

    /// Release a budget-expired request: record the silence and free the slot.
    ///
    /// The dispatcher only calls this when [`is_due`](Self::is_due) said so;
    /// an empty slot or a closed session is [`Ignored`](RefreshSettled::Ignored).
    /// A response that arrives after the release names an id that is no longer
    /// pending and is ignored, so the timeout cannot be double-recorded.
    pub(crate) fn take_timeout(&mut self, now: WatchTick) -> RefreshSettled {
        if !self.is_due(now) {
            return RefreshSettled::Ignored;
        }
        let follow_up = self.settle(now);
        RefreshSettled::Failed {
            record: format!(
                "the client did not answer {DIAGNOSTIC_REFRESH_METHOD} within the {} ms response \
                 budget: the request is dropped, the session keeps serving, and later input \
                 commits are still asked to refresh",
                self.budget,
            ),
            follow_up,
        }
    }

    /// The session is stopping: close the sender and retain nothing.
    ///
    /// A pending request is dropped rather than answered (the loop has stopped
    /// reading), and a due commit is dropped with it — the client asked the
    /// session to end, and a refresh request after `shutdown` would be a
    /// request the protocol says the client no longer owes an answer to.
    pub(crate) fn begin_shutdown(&mut self) {
        if self.pending.take().is_some() {
            self.observation.abandoned = self.observation.abandoned.saturating_add(1);
        }
        self.closed = true;
        self.due = false;
    }

    /// Free the slot and take the coalesced follow-up a due commit owes.
    fn settle(&mut self, now: WatchTick) -> Option<Request> {
        if self.pending.take().is_some() {
            self.observation.settled = self.observation.settled.saturating_add(1);
        }
        let owed = self.due && !self.closed && self.supported;
        self.due = false;
        owed.then(|| self.take_request(now))
    }

    /// The next uniquely identified refresh request; the only place that
    /// touches the sequence counter.
    fn take_request(&mut self, now: WatchTick) -> Request {
        self.sequence += 1;
        self.observation.requests = self.observation.requests.saturating_add(1);
        let id = RequestId::from(format!("{REFRESH_REQUEST_PREFIX}-{}", self.sequence));
        // LSP 3.17 defines this request's params as the empty `()` — a null
        // params value on the wire — and its result as `null`; nothing here
        // waits for the answer, so the params are not serialised from a type.
        let request = Request::new(
            id.clone(),
            DIAGNOSTIC_REFRESH_METHOD.to_string(),
            serde_json::Value::Null,
        );
        self.pending = Some(PendingRefresh { id, sent_at: now });
        request
    }
}

#[cfg(test)]
impl DiagnosticRefresh {
    /// The test-only response budget: a protocol session arms a millisecond
    /// budget so a timeout fires on the loop's own clock instead of the test
    /// sleeping past the production 30 seconds.
    pub(crate) fn set_budget(&mut self, budget: WatchTick) {
        self.budget = budget;
    }

    /// Whether a refresh request is in flight. Shutdown and cleanup tests
    /// assert the slot is genuinely empty.
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether a coalesced follow-up is owed.
    pub(crate) fn is_due_after_pending(&self) -> bool {
        self.due
    }

    /// One published, revision-moving document commit. The state-machine tests
    /// are about the slot, not about which route reached it, so they commit
    /// through one source; the source account has its own tests below.
    pub(crate) fn document_commit(&mut self, now: WatchTick) -> Option<Request> {
        self.note_input_commit(RefreshSource::DocumentEdit, true, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-advanced clock, the same discipline as the watcher batcher:
    /// nothing in this module reads `Instant::now`.
    struct FakeClock(WatchTick);

    impl FakeClock {
        fn new() -> FakeClock {
            FakeClock(0)
        }

        fn now(&self) -> WatchTick {
            self.0
        }

        fn advance(&mut self, millis: WatchTick) -> WatchTick {
            self.0 += millis;
            self.0
        }
    }

    /// A client that declared `workspace.diagnostic.refreshSupport`.
    fn supporting_client() -> lsp_types::ClientCapabilities {
        lsp_types::ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                diagnostic: Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                    refresh_support: Some(true),
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..lsp_types::ClientCapabilities::default()
        }
    }

    fn ok_response(id: RequestId) -> Response {
        Response::new_ok(id, serde_json::Value::Null)
    }

    fn error_response_for(id: RequestId, message: &str) -> Response {
        Response::new_err(
            id,
            lsp_server::ErrorCode::InvalidParams as i32,
            message.to_string(),
        )
    }

    #[test]
    fn only_an_explicit_refresh_support_opens_the_gate() {
        assert!(wants_diagnostic_refresh(&supporting_client()));
        assert!(!wants_diagnostic_refresh(
            &lsp_types::ClientCapabilities::default()
        ));
        let mut explicit_false = supporting_client();
        explicit_false
            .workspace
            .as_mut()
            .and_then(|workspace| workspace.diagnostic.as_mut())
            .expect("the supporting client names diagnostics")
            .refresh_support = Some(false);
        assert!(!wants_diagnostic_refresh(&explicit_false));
    }

    #[test]
    fn an_unsupported_client_is_never_given_a_request() {
        let mut scheduler =
            DiagnosticRefresh::for_client(&lsp_types::ClientCapabilities::default());
        let mut clock = FakeClock::new();
        assert!(scheduler.document_commit(clock.advance(10)).is_none());
        assert!(scheduler.document_commit(clock.advance(10)).is_none());
        assert_eq!(scheduler.deadline(), None);
        assert!(!scheduler.is_pending());
    }

    #[test]
    fn the_first_commit_takes_one_request_and_later_commits_coalesce_into_it() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let first = scheduler
            .document_commit(clock.advance(10))
            .expect("the first commit earns a request");
        assert_eq!(first.method, DIAGNOSTIC_REFRESH_METHOD);
        // Two further commits while the first is unanswered: nothing is sent,
        // and both are owed as one follow-up.
        assert!(scheduler.document_commit(clock.advance(10)).is_none());
        assert!(scheduler.document_commit(clock.advance(10)).is_none());
        assert!(scheduler.is_pending());
        assert!(scheduler.is_due_after_pending());
    }

    #[test]
    fn a_coalesced_commit_earns_exactly_one_follow_up_when_the_slot_frees() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let first = scheduler
            .document_commit(clock.advance(10))
            .expect("the first commit earns a request");
        for _ in 0..3 {
            assert!(scheduler.document_commit(clock.advance(1)).is_none());
        }
        let RefreshSettled::Settled {
            follow_up: Some(follow_up),
        } = scheduler.observe(&ok_response(first.id.clone()), clock.advance(1))
        else {
            panic!("the pending id settles, and a due commit owes the follow-up");
        };
        assert_eq!(follow_up.method, DIAGNOSTIC_REFRESH_METHOD);
        assert_ne!(follow_up.id, first.id);
        // Answering the follow-up settles the slot empty: no third request.
        let RefreshSettled::Settled { follow_up: None } =
            scheduler.observe(&ok_response(follow_up.id), clock.advance(1))
        else {
            panic!("the follow-up settles empty: no further commit arrived");
        };
        assert!(!scheduler.is_pending());
    }

    #[test]
    fn ids_are_unique_so_a_late_answer_cannot_settle_a_newer_request() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let first = scheduler
            .document_commit(clock.advance(0))
            .expect("a commit earns a request");
        scheduler.set_budget(5);
        assert!(!scheduler.is_due(clock.advance(4)));
        let RefreshSettled::Failed {
            record,
            follow_up: None,
        } = scheduler.take_timeout(clock.advance(5))
        else {
            panic!("the expired budget is recorded and the slot is freed");
        };
        assert!(record.contains(DIAGNOSTIC_REFRESH_METHOD));
        let second = scheduler
            .document_commit(clock.advance(0))
            .expect("the freed slot serves the next commit");
        assert_ne!(first.id, second.id);
        // The old answer arrives late: not ours, ignored, the new request
        // still pending.
        let RefreshSettled::Ignored = scheduler.observe(&ok_response(first.id), clock.now()) else {
            panic!("a late answer for a released id is ignored");
        };
        assert!(scheduler.is_pending());
    }

    #[test]
    fn an_error_response_is_recorded_and_settles_like_an_answer() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let request = scheduler
            .document_commit(clock.advance(0))
            .expect("a commit earns a request");
        let RefreshSettled::Failed {
            record,
            follow_up: None,
        } = scheduler.observe(
            &error_response_for(request.id.clone(), "client is closing"),
            clock.advance(1),
        )
        else {
            panic!("an error response is recorded");
        };
        assert!(record.contains(DIAGNOSTIC_REFRESH_METHOD));
        assert!(!scheduler.is_pending());
        let next = scheduler
            .document_commit(clock.advance(1))
            .expect("the failed slot is usable again");
        assert_ne!(next.id, request.id);
    }

    #[test]
    fn a_cancellation_settles_the_slot_without_recording_a_failure() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let request = scheduler
            .document_commit(clock.advance(0))
            .expect("a commit earns a request");
        assert!(scheduler.document_commit(clock.advance(1)).is_none());
        let RefreshSettled::Settled {
            follow_up: Some(follow_up),
        } = scheduler.observe_cancel(&request.id, clock.advance(1))
        else {
            panic!("cancelling the pending request settles it and follows up the due commit");
        };
        assert_ne!(follow_up.id, request.id);
        // A cancel for a foreign (or already-settled) id is not ours.
        let foreign = RequestId::from(42);
        let RefreshSettled::Ignored = scheduler.observe_cancel(&foreign, clock.advance(1)) else {
            panic!("a cancel for another request belongs to the cancellation registry");
        };
    }

    #[test]
    fn a_timeout_frees_the_slot_and_a_later_commit_still_earns_a_refresh() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        scheduler.set_budget(10);
        let first = scheduler
            .document_commit(clock.advance(0))
            .expect("a commit earns a request");
        assert_eq!(scheduler.deadline(), Some(10));
        let RefreshSettled::Ignored = scheduler.take_timeout(clock.advance(9)) else {
            panic!("the budget has not expired yet");
        };
        let RefreshSettled::Failed {
            record,
            follow_up: None,
        } = scheduler.take_timeout(clock.advance(10))
        else {
            panic!("the expired budget is recorded");
        };
        assert!(record.contains("response budget"));
        let second = scheduler
            .document_commit(clock.advance(1))
            .expect("the timeout did not block later requests");
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn shutdown_closes_the_sender_and_leaves_no_leftover_request() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let request = scheduler
            .document_commit(clock.advance(0))
            .expect("a commit earns a request");
        assert!(scheduler.document_commit(clock.advance(1)).is_none());
        scheduler.begin_shutdown();
        assert!(!scheduler.is_pending());
        assert!(!scheduler.is_due_after_pending());
        assert_eq!(scheduler.deadline(), None);
        assert!(!scheduler.is_due(clock.advance(100_000)));
        // Even the late answer to the dropped request settles nothing.
        let RefreshSettled::Ignored = scheduler.observe(&ok_response(request.id), clock.now())
        else {
            panic!("a closed scheduler owns no pending id");
        };
        assert!(scheduler.document_commit(clock.advance(1)).is_none());
    }

    // ------------------------------------------------- the refresh-reason account

    /// The widest the observation's one line may render.
    ///
    /// The account's field count is fixed, so this is a structural bound rather
    /// than one session's measurement: fourteen `u64` counters at their widest,
    /// the five source names with their counts, and the field labels. The
    /// session applies its own trace limit again when the line is sent.
    const SUMMARY_CHARACTER_LIMIT: usize = 1024;

    /// The report order and the counter slots cannot drift apart: a reordered
    /// `ALL` would print one source's count under another's name.
    #[test]
    fn every_source_reports_under_its_own_index() {
        for (index, source) in RefreshSource::ALL.iter().enumerate() {
            assert_eq!(source.index(), index, "{source:?}");
        }
        assert_eq!(RefreshSource::ALL.len(), RefreshSource::COUNT);
    }

    /// Every route is recorded, and a session that sends no refresh still knows
    /// what committed. The account is a fixed number of counters, not a log.
    #[test]
    fn every_source_is_counted_and_the_account_is_fixed_size() {
        let mut scheduler =
            DiagnosticRefresh::for_client(&lsp_types::ClientCapabilities::default());
        let mut clock = FakeClock::new();
        for source in RefreshSource::ALL {
            assert!(
                scheduler
                    .note_input_commit(source, true, clock.advance(1))
                    .is_none(),
                "a client that declared no refresh support is never asked"
            );
        }
        let observation = scheduler.observation();
        for source in RefreshSource::ALL {
            assert_eq!(observation.commits(source), 1, "{source:?}");
        }
        assert_eq!(observation.total(), RefreshSource::COUNT as u64);
        assert_eq!(observation.withheld(), observation.total());
        assert_eq!(observation.immediate(), 0);
        assert_eq!(observation.coalesced(), 0);
        assert_eq!(observation.requests(), 0);
        assert_eq!(
            observation.last_source(),
            Some(RefreshSource::BuildPublication)
        );
        assert!(
            std::mem::size_of::<RefreshObservation>() <= 128,
            "the account is a fixed number of counters: {} bytes",
            std::mem::size_of::<RefreshObservation>()
        );
    }

    /// A commit that moved no published revision is counted apart **and** asks
    /// for nothing: it never takes the free slot, and while a
    /// request is in flight it makes nothing coalesce — so one visible change
    /// is still one round of requests.
    #[test]
    fn a_commit_that_moved_no_revision_is_counted_but_asks_for_nothing() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();

        // Alone, a no-change commit is not a request and leaves no debt.
        assert!(
            scheduler
                .note_input_commit(RefreshSource::DocumentEdit, false, clock.advance(1))
                .is_none(),
            "a no-change commit is not a request"
        );
        assert!(!scheduler.is_pending(), "it took no slot");
        assert!(!scheduler.is_due_after_pending(), "and owed no follow-up");

        // With an effective commit in flight, a no-change commit does not
        // coalesce and leaves no follow-up owed.
        let first = scheduler
            .note_input_commit(RefreshSource::WatcherBatch, true, clock.advance(1))
            .expect("an effective commit takes the free slot");
        assert!(
            scheduler
                .note_input_commit(RefreshSource::BuildPublication, false, clock.advance(1))
                .is_none(),
            "a no-change commit behind one in flight asks for nothing"
        );
        assert!(
            !scheduler.is_due_after_pending(),
            "and owes that request no follow-up"
        );

        let observation = scheduler.observation();
        assert_eq!(observation.no_change(), 2);
        assert_eq!(observation.total(), 3);
        assert_eq!(observation.commits(RefreshSource::DocumentEdit), 1);
        assert_eq!(observation.commits(RefreshSource::WatcherBatch), 1);
        assert_eq!(observation.commits(RefreshSource::BuildPublication), 1);
        assert_eq!(observation.immediate(), 1);
        assert_eq!(observation.coalesced(), 0);
        assert_eq!(observation.requests(), 1);
        assert_eq!(
            observation.withheld(),
            0,
            "a no-change commit is not withheld"
        );
        assert_eq!(
            observation.last_source(),
            Some(RefreshSource::BuildPublication)
        );

        // Answering the one request owes nothing, and the slot is free for the
        // next real change: the no-change commits left no unsettled account.
        let RefreshSettled::Settled { follow_up: None } =
            scheduler.observe(&ok_response(first.id), clock.advance(1))
        else {
            panic!("a no-change commit coalesced nothing")
        };
        let second = scheduler
            .document_commit(clock.advance(1))
            .expect("the free slot is still there for a real change");
        let RefreshSettled::Settled { follow_up: None } =
            scheduler.observe(&ok_response(second.id), clock.advance(1))
        else {
            panic!("one real change owes one request and nothing more")
        };
        let observation = scheduler.observation();
        assert_eq!(observation.requests(), 2);
        assert_eq!(observation.settled(), 2);
        assert_eq!(observation.abandoned(), 0);
    }

    /// A storm behind one unanswered request is one request and one follow-up,
    /// however many commits it carried: the account counts, it does not grow.
    #[test]
    fn a_coalesced_storm_leaves_the_account_bounded() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        let first = scheduler
            .document_commit(clock.advance(1))
            .expect("the first commit earns a request");
        for _ in 0..10_000 {
            assert!(
                scheduler
                    .note_input_commit(RefreshSource::WatcherBatch, true, clock.advance(1))
                    .is_none()
            );
        }
        let observation = scheduler.observation();
        assert_eq!(observation.immediate(), 1);
        assert_eq!(observation.coalesced(), 10_000);
        assert_eq!(observation.commits(RefreshSource::WatcherBatch), 10_000);
        assert_eq!(observation.requests(), 1);
        let RefreshSettled::Settled {
            follow_up: Some(follow_up),
        } = scheduler.observe(&ok_response(first.id), clock.advance(1))
        else {
            panic!("the answer owes the one coalesced follow-up");
        };
        let observation = scheduler.observation();
        assert_eq!(observation.requests(), 2);
        assert_eq!(observation.settled(), 1);
        // Settling the follow-up settles the round: requests and settled meet.
        let RefreshSettled::Settled { follow_up: None } =
            scheduler.observe(&ok_response(follow_up.id), clock.advance(1))
        else {
            panic!("nothing further is owed");
        };
        let observation = scheduler.observation();
        assert_eq!(observation.requests(), observation.settled());
        assert_eq!(observation.abandoned(), 0);
    }

    /// A request still in flight when the session stops is abandoned, not
    /// settled, and a commit after shutdown is withheld rather than counted as
    /// a refresh the session never sent.
    #[test]
    fn shutdown_abandons_the_in_flight_request_and_withholds_later_commits() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        scheduler
            .document_commit(clock.advance(1))
            .expect("a commit earns a request");
        scheduler.begin_shutdown();
        let observation = scheduler.observation();
        assert_eq!(observation.requests(), 1);
        assert_eq!(observation.settled(), 0);
        assert_eq!(observation.abandoned(), 1);
        assert!(
            scheduler
                .note_input_commit(RefreshSource::WatcherBatch, true, clock.advance(1))
                .is_none()
        );
        let observation = scheduler.observation();
        assert_eq!(observation.withheld(), 1);
        assert_eq!(observation.requests(), 1);
    }

    /// The two entry points are counted apart, so an idle session's line can
    /// say which pulls the client sent beside the refreshes it earned.
    #[test]
    fn diagnostic_pulls_are_counted_by_entry_point() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        scheduler.note_diagnostic_pull(DiagnosticsPull::Document);
        scheduler.note_diagnostic_pull(DiagnosticsPull::Workspace);
        scheduler.note_diagnostic_pull(DiagnosticsPull::Workspace);
        let observation = scheduler.observation();
        assert_eq!(observation.pulls_by(DiagnosticsPull::Document), 1);
        assert_eq!(observation.pulls_by(DiagnosticsPull::Workspace), 2);
        assert_eq!(observation.requests(), 0);
        assert_eq!(observation.total(), 0);
    }

    /// One line, one shape, bounded even when every counter saturates.
    ///
    /// The account's field count is fixed, so the rendered line has a fixed
    /// worst case (fourteen `u64` fields and five source counters at their
    /// widest); the session bounds it once more at its trace limit before it is
    /// sent.
    #[test]
    fn the_summary_is_one_bounded_line() {
        let mut scheduler = DiagnosticRefresh::for_client(&supporting_client());
        let mut clock = FakeClock::new();
        scheduler.document_commit(clock.advance(1));
        scheduler.note_diagnostic_pull(DiagnosticsPull::Workspace);
        let summary = scheduler.observation().summary();
        assert!(summary.contains("workspace/diagnostic/refresh observation"));
        assert!(summary.contains("document_edit=1"), "{summary}");
        assert!(summary.contains("watcher_batch=0"), "{summary}");
        assert!(!summary.contains('\n'), "{summary}");
        assert!(
            summary.len() <= SUMMARY_CHARACTER_LIMIT,
            "{} bytes: {summary}",
            summary.len()
        );

        let saturated = RefreshObservation {
            commits: [u64::MAX; RefreshSource::COUNT],
            immediate: u64::MAX,
            coalesced: u64::MAX,
            withheld: u64::MAX,
            no_change: u64::MAX,
            requests: u64::MAX,
            settled: u64::MAX,
            abandoned: u64::MAX,
            document_pulls: u64::MAX,
            workspace_pulls: u64::MAX,
            last: Some(RefreshSource::WatcherDegradation),
        };
        let summary = saturated.summary();
        assert_eq!(saturated.total(), u64::MAX, "the fold saturates");
        assert!(!summary.contains('\n'));
        assert!(
            summary.len() <= SUMMARY_CHARACTER_LIMIT,
            "{} bytes: {summary}",
            summary.len()
        );
    }
}
