//! Lifecycle: initialize/initialized/shutdown/exit handshake and
//! cancellation tracking (design §15 M0).

use std::sync::{Arc, Mutex, PoisonError};

use lsp_server::{Request, RequestId, Response, ResponseError};

use crate::cancel::CancelToken;
use crate::server::pool::JobKey;

/// One active request's cancellation record.
#[derive(Debug, Clone)]
struct Entry {
    /// Whether a `$/cancelRequest` was observed. Kept next to the token rather
    /// than only inside it so `finish` can report the cancellation even after
    /// the token's owner has dropped its handle.
    cancelled: bool,
    /// The flag the request's computation reads at its own checkpoints
    /// ([`crate::analysis::snapshot::AnalysisSnapshot::cancelled`]). One atomic
    /// load, no lock: this is what makes a checkpoint affordable at every file
    /// boundary.
    token: CancelToken,
    /// The pool identity of the request this entry tracks, so a cancellation
    /// that arrives while the request is still queued can remove **that job**
    /// instead of waiting for a worker to pick it up.
    key: JobKey,
}

/// Cancellation state shared with the request pool. Only active request ids
/// are retained, so a late cancellation cannot poison a future reused id.
///
/// Each entry carries a [`CancelToken`] as well as the boolean: the boolean
/// answers "did the client cancel this id?" for the executor, and the token is
/// handed to the snapshot so the computation itself can stop at a safe point
/// [`cancel`](Self::cancel) moves both, so the executor's
/// `RequestCanceled` and the computation's early stop can never disagree about
/// the same event.
#[derive(Debug, Clone, Default)]
pub struct Cancellation {
    inner: Arc<Mutex<std::collections::HashMap<RequestId, Entry>>>,
}

impl Cancellation {
    pub fn new() -> Cancellation {
        Cancellation::default()
    }

    pub fn start(&self, id: &RequestId) {
        self.lock().insert(
            id.clone(),
            Entry {
                cancelled: false,
                token: CancelToken::new(),
                key: JobKey::allocate(),
            },
        );
    }

    /// Mark `id` cancelled and hand back the pool key it was scheduled under.
    ///
    /// `None` means the id has no active entry: a late cancellation for a
    /// request that already ended is not an error and must not reach a newer
    /// request that reused the id.
    pub fn cancel(&self, id: &RequestId) -> Option<JobKey> {
        let mut map = self.lock();
        let entry = map.get_mut(id)?;
        entry.cancelled = true;
        // Published to the computation's checkpoints in the same borrow:
        // there is no window in which the executor considers the request
        // cancelled and a reading checkpoint does not.
        entry.token.cancel();
        Some(entry.key)
    }

    pub(crate) fn shutdown_guard(&self) -> ShutdownCancellation {
        ShutdownCancellation(self.clone())
    }

    pub(crate) fn cancel_all(&self) {
        for entry in self.lock().values_mut() {
            entry.cancelled = true;
            entry.token.cancel();
        }
    }

    pub fn is_cancelled(&self, id: &RequestId) -> bool {
        self.lock()
            .get(id)
            .is_some_and(|entry| entry.cancelled || entry.token.is_cancelled())
    }

    /// Stop tracking `id` and return whether it was cancelled.
    pub fn finish(&self, id: &RequestId) -> bool {
        self.lock()
            .remove(id)
            .is_some_and(|entry| entry.cancelled || entry.token.is_cancelled())
    }

    /// The cancellation flag of an active request, cloned for the computation
    /// that will read it.
    ///
    /// `None` for an id with no entry: a request whose registration is gone has
    /// nothing left to cancel, and a token nobody can set would only pretend to
    /// be an interruption channel.
    pub fn token(&self, id: &RequestId) -> Option<CancelToken> {
        self.lock().get(id).map(|entry| entry.token.clone())
    }

    /// The pool identity of an active request, cloned out of its entry.
    pub fn key(&self, id: &RequestId) -> Option<JobKey> {
        self.lock().get(id).map(|entry| entry.key)
    }

    /// Lock the tracking map, recovering from a poisoned lock: the map holds
    /// one record per active request id and has no invariant a partial update
    /// could break — every access is a single map operation — so a panic in
    /// another thread cannot make it inconsistent. This lock is shared by the
    /// state owner and the request workers, and refusing every later request
    /// (the state owner would panic on the next `start`) because of one would
    /// turn request tracking into a session-ending outage.
    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<RequestId, Entry>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct ShutdownCancellation(Cancellation);

impl Drop for ShutdownCancellation {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}

/// One registered request's cancellation entry, owned until the pool takes it.
///
/// [`Cancellation::start`] and the `finish` that closes an entry are the two
/// ends of one record, and every path between them used to write the second end
/// by hand: the answered, the cancelled, the refused and the panicked. This
/// guard is the ownership, so the entry is removed **exactly once** on all of
/// them — including the one no handler wrote out by hand, a panic that unwound
/// between the registration and the answer.
///
/// The ownership moves to the worker in exactly one place,
/// [`schedule`](Self::schedule), which is the call the pool's
/// [`spawn`](super::pool::TaskPool::spawn) follows with nothing in between.
/// That ordering is what makes the transfer race-free: the worker cannot run
/// before the guard has given the entry up, so the worker's own `finish` and
/// the guard's `Drop` can never both remove the same entry.
#[derive(Debug)]
pub struct PendingRequest {
    /// `None` once the entry belongs to the pool.
    id: Option<RequestId>,
    cancels: Cancellation,
    /// The request's cancellation flag, captured while the entry is still this
    /// guard's. The job stamps it onto the snapshot it answers from, so the
    /// computation can observe the cancellation at its own checkpoints
    /// Taking the token does not take the entry over: the
    /// worker's own `finish` is still the one removal.
    token: Option<CancelToken>,
    /// The pool identity the worker schedules this request under; the client's
    /// later `$/cancelRequest` reaches the same queue entry by it.
    key: JobKey,
}

impl PendingRequest {
    /// Register `id` and take ownership of its entry until it is answered,
    /// refused, or handed to the pool.
    pub fn start(cancels: &Cancellation, id: &RequestId) -> PendingRequest {
        cancels.start(id);
        PendingRequest {
            id: Some(id.clone()),
            cancels: cancels.clone(),
            token: cancels.token(id),
            key: cancels.key(id).expect("the entry was just registered"),
        }
    }

    /// The cancellation flag this request's computation reads, when the entry
    /// is still registered.
    ///
    /// Read **before** [`schedule`](Self::schedule): the token is the entry's,
    /// and the entry survives the hand-off (only the id ownership moves), but
    /// reading it here keeps the two facts in one place.
    pub fn cancellation_token(&self) -> Option<CancelToken> {
        self.token.clone()
    }

    /// The pool identity this request is (or will be) queued under.
    pub fn key(&self) -> JobKey {
        self.key
    }

    /// Hand the entry to the pool: from here the worker finishes it when it
    /// answers, and this guard no longer owns it.
    ///
    /// Call this immediately before [`spawn`](super::pool::TaskPool::spawn),
    /// with nothing that can panic in between.
    pub fn schedule(&mut self) -> RequestId {
        self.id.take().expect("a pending request is scheduled once")
    }

    /// Close the entry now — the pool refused the job, so nothing else will.
    pub fn refuse(&mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if let Some(id) = self.id.take() {
            self.cancels.finish(&id);
        }
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Validate the `initialize` params (a `serde_json::Value` produced by
/// [`lsp_server::Connection::initialize_start`]); returns the parsed params.
pub fn parse_initialize(
    params: &serde_json::Value,
) -> Result<lsp_types::InitializeParams, ResponseError> {
    serde_json::from_value(params.clone()).map_err(|_| ResponseError {
        code: lsp_server::ErrorCode::InvalidParams as i32,
        message: "invalid initialize params".to_string(),
        data: None,
    })
}

/// Standard error response for a request sent in an invalid state.
pub fn error_response(
    id: RequestId,
    code: lsp_server::ErrorCode,
    message: impl Into<String>,
) -> Response {
    Response::new_err(id, code as i32, message.into())
}

/// Whether a message is the shutdown request.
pub fn is_shutdown(message: &lsp_server::Message) -> Option<&Request> {
    match message {
        lsp_server::Message::Request(request) if request.method == "shutdown" => Some(request),
        _ => None,
    }
}

/// Whether a message is the exit notification.
pub fn is_exit(message: &lsp_server::Message) -> bool {
    matches!(
        message,
        lsp_server::Message::Notification(n) if n.method == "exit"
    )
}

/// Whether a message is a `$/cancelRequest` notification; returns the id.
pub fn cancelled_id(message: &lsp_server::Message) -> Option<RequestId> {
    let lsp_server::Message::Notification(notification) = message else {
        return None;
    };
    if notification.method != "$/cancelRequest" {
        return None;
    }
    let params = notification
        .clone()
        .extract::<lsp_types::CancelParams>("$/cancelRequest")
        .ok()?;
    Some(match params.id {
        lsp_types::NumberOrString::Number(number) => RequestId::from(number),
        lsp_types::NumberOrString::String(string) => RequestId::from(string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_cancels_all_active_tokens_before_request_pool_teardown() {
        let cancellation = Cancellation::new();
        let first = RequestId::from(1);
        let second = RequestId::from(2);
        cancellation.start(&first);
        cancellation.start(&second);
        let token = cancellation.token(&first).expect("token");
        {
            let _shutdown = cancellation.shutdown_guard();
        }
        assert!(token.is_cancelled());
        assert!(cancellation.finish(&first));
        assert!(cancellation.finish(&second));
        cancellation.start(&first);
        assert!(!cancellation.is_cancelled(&first));
    }

    #[test]
    fn cancellation_tracks_only_active_requests() {
        let cancellation = Cancellation::new();
        let id = RequestId::from(7);

        cancellation.cancel(&id);
        cancellation.start(&id);
        assert!(!cancellation.is_cancelled(&id));

        cancellation.cancel(&id);
        assert!(cancellation.is_cancelled(&id));
        assert!(cancellation.finish(&id));
        assert!(!cancellation.is_cancelled(&id));

        cancellation.start(&id);
        assert!(!cancellation.finish(&id));
    }

    /// The entry a [`PendingRequest`] owns is removed **once**, on every path:
    /// answered by the worker after `schedule`, refused here, or unwound out of
    /// the handler that registered it.
    ///
    /// The observable is the property [`Cancellation`] exists for: only an
    /// *active* request id is tracked, so a late `$/cancelRequest` for an id
    /// whose entry is gone cannot poison the next request that reuses the id.
    #[test]
    fn a_pending_request_entry_is_removed_exactly_once() {
        let cancellation = Cancellation::new();
        let id = RequestId::from(11);

        // Unwound before the pool took it: the guard's own `Drop` removes the
        // entry, so a cancellation arriving afterwards finds nothing.
        let panicked = std::panic::catch_unwind({
            let cancellation = cancellation.clone();
            let id = id.clone();
            move || {
                let _pending = PendingRequest::start(&cancellation, &id);
                panic!("the handler unwound before scheduling");
            }
        });
        assert!(panicked.is_err(), "the injected unwind happened");
        cancellation.cancel(&id);
        assert!(
            !cancellation.is_cancelled(&id),
            "the unwound request left no entry, so the late cancellation finds none"
        );

        // Handed to the pool: the guard gave the entry up, and only the worker's
        // own `finish` may still close it.
        let mut pending = PendingRequest::start(&cancellation, &id);
        cancellation.cancel(&id);
        assert!(cancellation.is_cancelled(&id), "a registered entry tracks");
        let handed_off = pending.schedule();
        cancellation.cancel(&handed_off);
        assert!(
            cancellation.finish(&handed_off),
            "the worker that was handed the entry still closes it"
        );

        // Refused by the pool: the guard closes it once, and a second finish
        // finds nothing to close.
        let mut refused = PendingRequest::start(&cancellation, &id);
        refused.refuse();
        assert!(
            !cancellation.finish(&id),
            "the entry is gone, so the worker's own finish finds nothing"
        );
    }

    /// One cancellation reaches both facts the entry carries: the executor's
    /// flag and the computation's token. A client that cancels a
    /// queued request therefore stops it *and* refuses it — the two can never
    /// disagree about the same event.
    #[test]
    fn a_cancellation_moves_the_entry_and_its_token() {
        let cancellation = Cancellation::new();
        let id = RequestId::from(9);
        assert!(
            cancellation.token(&id).is_none(),
            "an id with no entry has nothing to cancel"
        );

        cancellation.start(&id);
        let token = cancellation
            .token(&id)
            .expect("a registered request carries a token");
        assert!(!token.is_cancelled());

        cancellation.cancel(&id);
        assert!(
            token.is_cancelled(),
            "the computation's checkpoint sees the cancellation immediately"
        );
        assert!(cancellation.is_cancelled(&id));

        assert!(cancellation.finish(&id), "the entry was cancelled");
        assert!(
            cancellation.token(&id).is_none(),
            "finishing removes the entry, so a reused id starts clean"
        );
    }

    /// The guard carries the entry's token, and cancelling through the map
    /// reaches it: the token a job stamps onto its snapshot is the request's own,
    /// not a copy that could miss the event.
    #[test]
    fn the_pending_guard_hands_out_the_entrys_token() {
        let cancellation = Cancellation::new();
        let id = RequestId::from(12);
        let pending = PendingRequest::start(&cancellation, &id);
        let token = pending
            .cancellation_token()
            .expect("the guard carries the entry's token");

        cancellation.cancel(&id);
        assert!(
            token.is_cancelled(),
            "the job's token is the one the cancellation moved"
        );
        assert!(
            pending.cancellation_token().is_some(),
            "reading the token does not take the entry over"
        );
    }

    /// `finish` reports a cancellation however it was observed, including one
    /// written straight into the token: answer paths decide between the answer
    /// and `RequestCanceled` from this return value, so it must never report
    /// "not cancelled" for a computation that stopped.
    #[test]
    fn finish_reports_a_token_cancelled_directly() {
        let cancellation = Cancellation::new();
        let id = RequestId::from(13);
        cancellation.start(&id);
        cancellation
            .token(&id)
            .expect("a registered request carries a token")
            .cancel();

        assert!(
            cancellation.finish(&id),
            "a cancelled token is a cancelled request"
        );
    }
}
