// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Bidirectional request ID and token mapping.
//!
//! The broker always remaps client request IDs before forwarding them to a
//! backend, including single-target requests, so single-target and broadcast
//! traffic share one path:
//!
//! ```text
//! client request 17
//!   |-- backend A request "hapx/req/1"
//!   `-- backend B request "hapx/req/2"
//! ```
//!
//! Backend-originated requests are remapped the other way, because separate
//! backends can both emit request ID `1`:
//!
//! ```text
//! backend A request 1 -> client request "hapx/backend/0/1"
//! backend B request 1 -> client request "hapx/backend/1/1"
//! ```
//!
//! The same namespace isolation applies to `$/cancelRequest` IDs,
//! work-done/partial-result tokens, and dynamic registration IDs. When a
//! backend exits, every pending request assigned to it is failed and its ID
//! and token mappings are removed.
//!
//! A token mapping has one owner and one end: the `end` of its work-done
//! stream releases it, and a token a request declared as its
//! `partialResultToken` is released when that request finishes. Releasing
//! removes both the forward and the reverse row, so a long-lived backend's
//! completed work-done streams never accumulate in memory, and the original
//! token keeps its JSON type on the way back.

use std::collections::HashMap;

use lsp_server::{RequestId, Response};
use serde_json::Value;

use crate::lsp::{ProjectId, router::Aggregation};

/// A client request currently pending backend responses.
#[derive(Debug)]
pub(crate) struct PendingRequest {
    pub method: String,
    /// `None` for single-target requests whose response relays as-is.
    pub aggregation: Option<Aggregation>,
    pub targets: Vec<ProjectId>,
    pub backend_ids: Vec<(ProjectId, RequestId)>,
    /// Successful backend results in target order (broadcasts only).
    pub responses: Vec<Value>,
    pub remaining: usize,
    pub cancelled: bool,
    /// The client's `partialResultToken`, when the request declared one.
    ///
    /// A partial-result token is owned by the request that asked for partial
    /// results: every mapping a backend's `$/progress` produces for it is
    /// released when that request finishes, instead of surviving until the
    /// backend exits.
    pub partial_result_token: Option<Value>,
}

/// One namespaced progress/partial-result token.
#[derive(Debug, Clone, PartialEq)]
struct MappedToken {
    /// The backend the original token came from.
    project: ProjectId,
    /// The backend's original token, with its JSON type intact.
    original: Value,
    /// The client-visible token (always a broker-owned string).
    client: String,
}

/// Both halves of the progress-token namespace.
///
/// The forward row is keyed by `(project, canonical original)` so two backends
/// using the same token never share a client-visible value. The reverse row is
/// keyed by the client-visible string, so a client cancellation routes back to
/// the owning project. The two rows are written and removed **together**: a
/// token has exactly one lifecycle (its `end`, its request's completion, or its
/// backend's exit), and a released identity is never handed out again.
#[derive(Debug, Default)]
struct TokenRows {
    forward: HashMap<(ProjectId, String), MappedToken>,
    reverse: HashMap<String, MappedToken>,
}

/// What to do with a backend response.
#[derive(Debug)]
pub(crate) enum ResponseOutcome {
    /// The response matches no tracked request (late or duplicated).
    Unknown,
    /// Single-target request: relay `response` to the client with `client_id`.
    Relay {
        client_id: RequestId,
        response: Response,
    },
    /// Broadcast finished: aggregate `responses` and answer once.
    Complete {
        client_id: RequestId,
        aggregation: Aggregation,
        responses: Vec<Value>,
    },
    /// A target failed before completion; fail the whole client request.
    Failed {
        client_id: RequestId,
        message: String,
    },
    /// More target responses are still expected.
    StillPending,
}

/// A pending request failed because a target backend went away.
#[derive(Debug)]
pub(crate) struct FailedRequest {
    pub client_id: RequestId,
    pub method: String,
    pub message: String,
}

/// Owns every bidirectional mapping for the broker.
#[derive(Debug, Default)]
pub(crate) struct IdMap {
    /// Client request id -> pending request (broadcasts and single targets).
    pending: HashMap<RequestId, PendingRequest>,
    /// (project, backend request id) -> client request id.
    backend_to_client: HashMap<(ProjectId, RequestId), RequestId>,
    /// Client id of a backend-originated request -> its own id at the backend.
    inbound: HashMap<RequestId, (ProjectId, RequestId)>,
    /// Namespaced progress/partial-result tokens: see [`TokenRows`].
    token_rows: TokenRows,
    /// Response slot of each backend id, so broadcasts stay in target order
    /// even when replies arrive out of order.
    slots: HashMap<(ProjectId, RequestId), usize>,
    next_seq: u64,
}

impl IdMap {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register a client request bound for `targets` and allocate fresh
    /// backend request IDs. Returns the `(project, backend id)` pairs the
    /// caller must send the request to.
    pub(crate) fn register(
        &mut self,
        client_id: RequestId,
        method: &str,
        targets: Vec<ProjectId>,
        aggregation: Option<Aggregation>,
    ) -> Vec<(ProjectId, RequestId)> {
        let mut backend_ids = Vec::with_capacity(targets.len());
        for (index, project) in targets.iter().copied().enumerate() {
            let backend_id = RequestId::from(format!("hapx/req/{}", self.next_seq));
            self.next_seq += 1;
            self.backend_to_client
                .insert((project, backend_id.clone()), client_id.clone());
            self.slots.insert((project, backend_id.clone()), index);
            backend_ids.push((project, backend_id));
        }
        self.pending.insert(
            client_id.clone(),
            PendingRequest {
                method: method.to_string(),
                aggregation,
                targets,
                backend_ids: backend_ids.clone(),
                responses: Vec::new(),
                remaining: backend_ids.len(),
                cancelled: false,
                partial_result_token: None,
            },
        );
        backend_ids
    }

    /// Attach the client's `partialResultToken` to a registered request.
    ///
    /// The request now owns every mapping that token produces, so finishing it
    /// (success, failure, cancellation, or backend exit) releases them.
    pub(crate) fn track_partial_result(&mut self, client_id: &RequestId, token: Value) {
        if let Some(pending) = self.pending.get_mut(client_id) {
            pending.partial_result_token = Some(token);
        }
    }

    /// Handle a response received from a backend. Removes the completed
    /// request and returns the outcome for the event loop.
    pub(crate) fn backend_response(
        &mut self,
        project: ProjectId,
        backend_id: &RequestId,
        response: Response,
    ) -> ResponseOutcome {
        let Some(client_id) = self
            .backend_to_client
            .get(&(project, backend_id.clone()))
            .cloned()
        else {
            return ResponseOutcome::Unknown;
        };
        let Some(mut pending) = self.pending.remove(&client_id) else {
            // Stale row of an already-finished request; drop it.
            self.backend_to_client
                .remove(&(project, backend_id.clone()));
            self.slots.remove(&(project, backend_id.clone()));
            return ResponseOutcome::Unknown;
        };
        let Some(aggregation) = pending.aggregation else {
            self.remove_rows(&pending);
            return ResponseOutcome::Relay {
                client_id,
                response,
            };
        };
        match response.response_result {
            Err(e) => {
                self.remove_rows(&pending);
                ResponseOutcome::Failed {
                    client_id,
                    message: e.message,
                }
            }
            Ok(value) => {
                // Accepting this target's result consumes the rows that named
                // it. A duplicate response from the same backend therefore
                // matches nothing, instead of being counted as a second
                // completion while other targets are still pending.
                self.backend_to_client
                    .remove(&(project, backend_id.clone()));
                let slot = self
                    .slots
                    .remove(&(project, backend_id.clone()))
                    .expect("registered backend ids always carry a slot");
                while pending.responses.len() <= slot {
                    pending.responses.push(Value::Null);
                }
                pending.responses[slot] = value;
                pending.remaining -= 1;
                if pending.remaining > 0 {
                    self.pending.insert(client_id, pending);
                    ResponseOutcome::StillPending
                } else {
                    self.remove_rows(&pending);
                    ResponseOutcome::Complete {
                        client_id,
                        aggregation,
                        responses: pending.responses,
                    }
                }
            }
        }
    }

    /// Backend IDs to send `$/cancelRequest` to for a client request id.
    /// The client request id a backend id was allocated for, if any.
    ///
    /// The debug-build trace uses this to name both sides of a rewrite on one
    /// line: a request that arrived as `client_id` and left as `backend_id`
    /// can be joined from either direction. Debug builds only, like the trace
    /// itself.
    #[cfg(debug_assertions)]
    pub(crate) fn client_id_for(
        &self,
        project: ProjectId,
        backend_id: &RequestId,
    ) -> Option<RequestId> {
        self.backend_to_client
            .get(&(project, backend_id.clone()))
            .cloned()
    }

    pub(crate) fn cancel_targets(&self, client_id: &RequestId) -> Vec<(ProjectId, RequestId)> {
        self.pending
            .get(client_id)
            .map(|pending| pending.backend_ids.clone())
            .unwrap_or_default()
    }

    /// Mark the client request as cancelled (responses may still arrive).
    pub(crate) fn mark_cancelled(&mut self, client_id: &RequestId) {
        if let Some(pending) = self.pending.get_mut(client_id) {
            pending.cancelled = true;
        }
    }

    /// Allocate a namespaced client request ID for a backend-originated
    /// request and remember how to restore its original ID later.
    pub(crate) fn inbound_request(
        &mut self,
        project: ProjectId,
        backend_id: RequestId,
    ) -> RequestId {
        let client_id = RequestId::from(format!("hapx/backend/{}/{}", project.0, self.next_seq));
        self.next_seq += 1;
        self.inbound
            .insert(client_id.clone(), (project, backend_id));
        client_id
    }

    /// The backend request a client response answers, without consuming the
    /// mapping.
    ///
    /// [`IdMap::inbound_response`] removes the entry because the relay needs
    /// it exactly once; the debug-build trace needs to *name* the same pair
    /// before that happens, so it reads through this instead of racing the
    /// relay for the mapping. Debug builds only, like its caller: a release
    /// build has no trace to feed and no second reader of the mapping.
    #[cfg(debug_assertions)]
    pub(crate) fn inbound_target(&self, client_id: &RequestId) -> Option<(ProjectId, RequestId)> {
        self.inbound.get(client_id).cloned()
    }

    /// Restore the original backend request ID for a client response to a
    /// backend-originated request.
    pub(crate) fn inbound_response(
        &mut self,
        client_id: &RequestId,
    ) -> Option<(ProjectId, RequestId)> {
        self.inbound.remove(client_id)
    }

    /// Map a work-done/partial-result token to a project-namespaced value.
    ///
    /// Mapping is idempotent for as long as the mapping lives: every `begin`,
    /// `report` and `end` of one work-done stream sees the same client token.
    pub(crate) fn map_token(&mut self, project: ProjectId, token: &Value) -> Value {
        let key = token_key(project, token);
        if let Some(mapped) = self.token_rows.forward.get(&key) {
            return Value::String(mapped.client.clone());
        }
        let client = format!("hapx/progress/{}/{}", project.0, self.next_seq);
        self.next_seq += 1;
        let mapped = MappedToken {
            project,
            original: token.clone(),
            client,
        };
        self.token_rows.forward.insert(key, mapped.clone());
        self.token_rows
            .reverse
            .insert(mapped.client.clone(), mapped.clone());
        Value::String(mapped.client)
    }

    /// Reverse [`IdMap::map_token`] and release the mapping; `None` when the
    /// client token is unknown (or not a token the broker handed out).
    ///
    /// Releasing removes **both** rows, so a token's whole lifecycle returns
    /// the map to its baseline. The original token is returned with its JSON
    /// type intact: an integer token stays a number, a string token stays a
    /// string, and `50` never round-trips as `"50"`.
    pub(crate) fn unmap_token(&mut self, token: &Value) -> Option<(ProjectId, Value)> {
        let mapped = self.token_rows.reverse.remove(token.as_str()?)?;
        self.token_rows
            .forward
            .remove(&token_key(mapped.project, &mapped.original));
        Some((mapped.project, mapped.original))
    }

    /// Resolve a client-visible token to its `(project, original)` pair
    /// **without** consuming the mapping.
    ///
    /// Cancelling a progress token must not end its identity: the backend may
    /// still report on the same token, and those reports must keep reaching the
    /// client under the token the client already knows.
    pub(crate) fn resolve_token(&self, token: &Value) -> Option<(ProjectId, Value)> {
        self.token_rows
            .reverse
            .get(token.as_str()?)
            .map(|mapped| (mapped.project, mapped.original.clone()))
    }

    /// Clean up the mappings of a dead backend and retrieve every pending
    /// client request that must fail because of it.
    pub(crate) fn project_exited(&mut self, project: ProjectId) -> Vec<FailedRequest> {
        let pending = std::mem::take(&mut self.pending);
        let mut failed = Vec::new();
        for (client_id, request) in pending {
            if request.targets.contains(&project) {
                self.remove_rows(&request);
                failed.push(FailedRequest {
                    client_id,
                    method: request.method,
                    message: format!("backend for project {} is no longer available", project.0),
                });
            } else {
                self.pending.insert(client_id, request);
            }
        }
        self.inbound
            .retain(|_, (project_id, _)| *project_id != project);
        self.token_rows
            .forward
            .retain(|(project_id, _), _| *project_id != project);
        self.token_rows
            .reverse
            .retain(|_, mapped| mapped.project != project);
        failed
    }

    /// Drop every row of a finished request's backend ids and partial-result
    /// token.
    fn remove_rows(&mut self, pending: &PendingRequest) {
        for (project, backend_id) in &pending.backend_ids {
            self.backend_to_client
                .remove(&(*project, backend_id.clone()));
            self.slots.remove(&(*project, backend_id.clone()));
        }
        if let Some(token) = &pending.partial_result_token {
            let key = canonical_token(token);
            // One request can reach several projects, and each namespaces the
            // token on its own: release every project's mapping.
            for (project, _) in &pending.backend_ids {
                self.remove_token_key(*project, &key);
            }
        }
    }

    /// Remove one token's forward and reverse rows, if the pair is present.
    fn remove_token_key(&mut self, project: ProjectId, canonical: &str) {
        if let Some(mapped) = self
            .token_rows
            .forward
            .remove(&(project, canonical.to_owned()))
        {
            self.token_rows.reverse.remove(&mapped.client);
        }
    }

    /// Live token rows: forward plus reverse. Test-only instrumentation for the
    /// regression that a token's whole lifecycle returns to the baseline.
    #[cfg(test)]
    pub(crate) fn token_row_count(&self) -> usize {
        self.token_rows.forward.len() + self.token_rows.reverse.len()
    }

    /// Live routing rows as `(pending, backend_to_client, slots)`. Test-only
    /// instrumentation for the regression that a finished or failed request
    /// leaves no orphan row behind.
    #[cfg(test)]
    pub(crate) fn routing_row_counts(&self) -> (usize, usize, usize) {
        (
            self.pending.len(),
            self.backend_to_client.len(),
            self.slots.len(),
        )
    }
}

/// The forward key of one token: the project plus the token's canonical JSON.
fn token_key(project: ProjectId, token: &Value) -> (ProjectId, String) {
    (project, canonical_token(token))
}

/// A token's canonical JSON text, which is what both rows key on.
fn canonical_token(token: &Value) -> String {
    serde_json::to_string(token).expect("a JSON token always serializes")
}

#[cfg(test)]
mod tests {
    //! White-box unit tests for [`super::IdMap`].

    use std::collections::HashSet;

    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    const P0: ProjectId = ProjectId(0);
    const P1: ProjectId = ProjectId(1);

    fn numeric(client: i32) -> RequestId {
        RequestId::from(client)
    }

    fn string_id(client: &str) -> RequestId {
        RequestId::from(client.to_string())
    }

    /// The plain payload of an id, immune to `Display` quoting string ids.
    fn raw_id(id: &RequestId) -> String {
        id.to_string().trim_matches('"').to_string()
    }

    fn ok_response(id: RequestId, value: Value) -> Response {
        Response::new_ok(id, value)
    }

    fn err_response(id: RequestId, message: &str) -> Response {
        Response::new_err(
            id,
            lsp_server::ErrorCode::InternalError as i32,
            message.to_string(),
        )
    }

    /// Panic unless `outcome` relays `expected_client`; return the response.
    fn assert_relay(outcome: ResponseOutcome, expected_client: &RequestId) -> Response {
        match outcome {
            ResponseOutcome::Relay {
                client_id,
                response,
            } => {
                assert_eq!(
                    &client_id, expected_client,
                    "relayed to the wrong client id"
                );
                response
            }
            other => panic!("expected Relay for {expected_client:?}, got {other:?}"),
        }
    }

    /// Deterministic Fisher-Yates permutation of `0..len` driven by `seed`,
    /// giving the property tests arbitrary response orders.
    fn seeded_shuffle(seed: u64, len: usize) -> Vec<usize> {
        let mut state = seed;
        let mut next = move || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let mut order: Vec<usize> = (0..len).collect();
        for i in (1..len).rev() {
            order.swap(i, (next() % (i as u64 + 1)) as usize);
        }
        order
    }

    /// Any numeric or string client id.
    fn any_request_id() -> impl Strategy<Value = RequestId> {
        prop_oneof![
            any::<i32>().prop_map(RequestId::from),
            prop::collection::vec(any::<char>(), 0..16)
                .prop_map(|chars| RequestId::from(chars.into_iter().collect::<String>())),
        ]
    }

    #[test]
    fn backend_ids_are_unique_and_namespaced() {
        let mut map = IdMap::new();
        let ids = map.register(
            numeric(1),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::AwaitAll),
        );
        assert_eq!(ids.len(), 2, "one backend id per target");
        assert_eq!(ids[0].0, P0);
        assert_eq!(ids[1].0, P1);
        assert_ne!(ids[0].1, ids[1].1, "targets never share a backend id");
        for (_, backend_id) in &ids {
            assert!(
                raw_id(backend_id).starts_with("hapx/req/"),
                "unexpected backend id {backend_id}"
            );
        }
        // The monotonic counter keeps later registers off earlier ids.
        let later = map.register(numeric(2), "workspace/symbol", vec![P0], None);
        assert_ne!(later[0].1, ids[0].1);
        assert_ne!(later[0].1, ids[1].1);
    }

    #[test]
    fn numeric_and_string_client_ids_round_trip() {
        for client_id in [RequestId::from(7), RequestId::from("req-42".to_string())] {
            let mut map = IdMap::new();
            let ids = map.register(client_id.clone(), "textDocument/hover", vec![P0], None);
            let (project, backend_id) = ids[0].clone();
            let outcome = map.backend_response(
                project,
                &backend_id,
                ok_response(backend_id.clone(), json!("ok")),
            );
            let response = assert_relay(outcome, &client_id);
            match response.response_result {
                Ok(value) => assert_eq!(value, json!("ok")),
                Err(e) => panic!("single-target response must relay, got error {}", e.message),
            }
        }
    }

    #[test]
    fn numeric_and_string_ids_are_distinct_keys() {
        let mut map = IdMap::new();
        map.register(
            RequestId::from(1),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::AwaitAll),
        );
        map.register(
            RequestId::from("1".to_string()),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::AwaitAll),
        );
        // The numeric and the string "1" live in separate pending requests
        // with their own backend ids.
        assert_ne!(
            map.cancel_targets(&RequestId::from(1)),
            map.cancel_targets(&RequestId::from("1".to_string())),
            "numeric 1 and string \"1\" must not alias"
        );
    }

    #[test]
    fn out_of_order_responses_fill_target_order_slots() {
        let mut map = IdMap::new();
        let client_id = numeric(9);
        let ids = map.register(
            client_id.clone(),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::AwaitAll),
        );
        let (b0_project, b0) = ids[0].clone();
        let (b1_project, b1) = ids[1].clone();
        assert_eq!(b0_project, P0);
        assert_eq!(b1_project, P1);

        // Target 1 answers first: still pending.
        let first = map.backend_response(b1_project, &b1, ok_response(b1.clone(), json!("a1")));
        assert!(
            matches!(first, ResponseOutcome::StillPending),
            "expected StillPending, got {first:?}"
        );

        // Target 0 answers last: exactly one Complete, target order.
        let second = map.backend_response(b0_project, &b0, ok_response(b0.clone(), json!("a0")));
        match second {
            ResponseOutcome::Complete {
                client_id: got,
                aggregation,
                responses,
            } => {
                assert_eq!(got, client_id);
                assert_eq!(aggregation, Aggregation::AwaitAll);
                assert_eq!(
                    responses,
                    vec![json!("a0"), json!("a1")],
                    "responses must stay in target order, not arrival order"
                );
            }
            other => panic!("expected Complete, got {other:?}"),
        }

        // A late duplicate matches nothing.
        let late = map.backend_response(b1_project, &b1, ok_response(b1.clone(), json!("a1")));
        assert!(matches!(late, ResponseOutcome::Unknown));
    }

    #[test]
    fn a_duplicate_backend_response_before_completion_changes_nothing() {
        let mut map = IdMap::new();
        let client_id = numeric(31);
        let ids = map.register(
            client_id.clone(),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::Concat),
        );
        let (p0, b0) = ids[0].clone();
        let (p1, b1) = ids[1].clone();

        // P0 answers once: still pending, and its rows are consumed.
        let first = map.backend_response(p0, &b0, ok_response(b0.clone(), json!("p0")));
        assert!(matches!(first, ResponseOutcome::StillPending), "{first:?}");
        assert_eq!(
            map.routing_row_counts(),
            (1, 1, 1),
            "the accepted target's rows are gone; P1's are still live"
        );

        // P0 answers again before P1: this must not count as a completion.
        let duplicate = map.backend_response(p0, &b0, ok_response(b0.clone(), json!("late")));
        assert!(
            matches!(duplicate, ResponseOutcome::Unknown),
            "a duplicate response is not a completion, got {duplicate:?}"
        );

        // P1's real result is what completes the broadcast, in target order.
        let complete = map.backend_response(p1, &b1, ok_response(b1.clone(), json!("p1")));
        match complete {
            ResponseOutcome::Complete {
                client_id: got,
                responses,
                ..
            } => {
                assert_eq!(got, client_id);
                assert_eq!(responses, vec![json!("p0"), json!("p1")]);
            }
            other => panic!("expected P1 to complete the broadcast, got {other:?}"),
        }
        assert_eq!(
            map.routing_row_counts(),
            (0, 0, 0),
            "no orphan row survives the terminal reply"
        );
    }

    #[test]
    fn three_targets_keep_every_result_in_any_order_and_null_is_a_result() {
        let mut map = IdMap::new();
        let targets = vec![P0, P1, ProjectId(2)];
        let ids = map.register(
            numeric(41),
            "workspace/symbol",
            targets,
            Some(Aggregation::Concat),
        );
        // Answer in a scrambled order, one target with a null payload.
        let order = [2usize, 0, 1];
        let payloads = [json!(null), json!("zero"), json!(1)];
        let mut completed = None;
        for (position, index) in order.iter().enumerate() {
            let (project, backend_id) = ids[*index].clone();
            let outcome = map.backend_response(
                project,
                &backend_id,
                ok_response(backend_id.clone(), payloads[*index].clone()),
            );
            if position + 1 < order.len() {
                assert!(
                    matches!(outcome, ResponseOutcome::StillPending),
                    "{outcome:?}"
                );
            } else {
                completed = Some(outcome);
            }
        }
        match completed.expect("the last answer completes") {
            ResponseOutcome::Complete { responses, .. } => assert_eq!(
                responses,
                vec![json!(null), json!("zero"), json!(1)],
                "responses stay in target order, and null is a result"
            ),
            other => panic!("expected Complete, got {other:?}"),
        }
        assert_eq!(map.routing_row_counts(), (0, 0, 0));
    }

    #[test]
    fn a_duplicate_error_never_overwrites_an_accepted_success() {
        let mut map = IdMap::new();
        let ids = map.register(
            numeric(51),
            "workspace/applyEdit",
            vec![P0, P1],
            Some(Aggregation::MergeEdits),
        );
        let (p0, b0) = ids[0].clone();
        let (p1, b1) = ids[1].clone();

        let first = map.backend_response(p0, &b0, ok_response(b0.clone(), json!("p0")));
        assert!(matches!(first, ResponseOutcome::StillPending));
        // The same target now reports an error. Its id was already consumed by
        // the accepted success, so the duplicate cannot fail the request or
        // overwrite that success.
        let duplicate = map.backend_response(p0, &b0, err_response(b0.clone(), "duplicate"));
        assert!(
            matches!(duplicate, ResponseOutcome::Unknown),
            "a duplicate error must not fail a request whose success was accepted: {duplicate:?}"
        );
        let complete = map.backend_response(p1, &b1, ok_response(b1.clone(), json!("p1")));
        match complete {
            ResponseOutcome::Complete { responses, .. } => {
                assert_eq!(responses, vec![json!("p0"), json!("p1")]);
            }
            other => panic!("expected Complete with both successes, got {other:?}"),
        }
        assert_eq!(map.routing_row_counts(), (0, 0, 0));
    }

    #[test]
    fn an_error_fails_the_whole_request_exactly_once() {
        let mut map = IdMap::new();
        let ids = map.register(
            numeric(61),
            "workspace/applyEdit",
            vec![P0, P1],
            Some(Aggregation::MergeEdits),
        );
        let (p0, b0) = ids[0].clone();
        let (p1, b1) = ids[1].clone();

        let failed = map.backend_response(p0, &b0, err_response(b0.clone(), "rejected"));
        assert!(
            matches!(failed, ResponseOutcome::Failed { .. }),
            "{failed:?}"
        );
        assert_eq!(
            map.routing_row_counts(),
            (0, 0, 0),
            "a failed request leaves no row for its surviving target"
        );
        // The surviving target's real answer and the same target's repeat are
        // both unknown: the terminal reply happened exactly once.
        let late_ok = map.backend_response(p1, &b1, ok_response(b1.clone(), json!(null)));
        assert!(matches!(late_ok, ResponseOutcome::Unknown));
        let late_err = map.backend_response(p0, &b0, err_response(b0.clone(), "rejected"));
        assert!(matches!(late_err, ResponseOutcome::Unknown));
    }

    #[test]
    fn broadcast_error_fails_whole_request() {
        let mut map = IdMap::new();
        map.register(
            numeric(3),
            "workspace/applyEdit",
            vec![P0, P1],
            Some(Aggregation::MergeEdits),
        );
        let ids = map.cancel_targets(&numeric(3));
        let (p0, b0) = ids[0].clone();
        let (p1, b1) = ids[1].clone();

        let failed = map.backend_response(p0, &b0, err_response(b0.clone(), "edit rejected"));
        match failed {
            ResponseOutcome::Failed { client_id, message } => {
                assert_eq!(client_id, numeric(3));
                assert_eq!(message, "edit rejected");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // The surviving target's response now matches nothing.
        let late = map.backend_response(p1, &b1, ok_response(b1.clone(), json!(null)));
        assert!(
            matches!(late, ResponseOutcome::Unknown),
            "failed broadcast must be fully removed, got {late:?}"
        );
    }

    #[test]
    fn single_target_relays_ok_and_err_unchanged() {
        let mut map = IdMap::new();
        let ids = map.register(numeric(11), "textDocument/formatting", vec![P0], None);
        let (project, backend_id) = ids[0].clone();
        let outcome = map.backend_response(
            project,
            &backend_id,
            ok_response(backend_id.clone(), json!({"edit": true})),
        );
        let response = assert_relay(outcome, &numeric(11));
        match response.response_result {
            Ok(value) => assert_eq!(value, json!({"edit": true})),
            Err(e) => panic!("single-target Ok must relay, got error {}", e.message),
        }

        let ids = map.register(numeric(12), "textDocument/formatting", vec![P0], None);
        let (project, backend_id) = ids[0].clone();
        let outcome = map.backend_response(
            project,
            &backend_id,
            err_response(backend_id.clone(), "no formatter"),
        );
        let response = assert_relay(outcome, &numeric(12));
        match response.response_result {
            Ok(_) => panic!("single-target error must relay as an error"),
            Err(e) => assert_eq!(e.message, "no formatter"),
        }
    }

    #[test]
    fn cancellation_resolves_to_backend_ids() {
        let mut map = IdMap::new();
        let expected = map.register(
            numeric(4),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::Concat),
        );
        assert_eq!(expected.len(), 2);
        assert_eq!(map.cancel_targets(&numeric(4)), expected);
        assert_eq!(
            map.cancel_targets(&numeric(99)),
            Vec::new(),
            "unknown ids cancel to nothing"
        );

        map.mark_cancelled(&numeric(4));
        assert!(
            map.pending.get(&numeric(4)).unwrap().cancelled,
            "mark_cancelled must be visible on the pending request"
        );
        map.mark_cancelled(&numeric(98));
        assert_eq!(
            map.cancel_targets(&numeric(4)),
            expected,
            "cancelling again is stable"
        );
    }

    #[test]
    fn inbound_ids_are_per_project() {
        let mut map = IdMap::new();
        let a = map.inbound_request(P0, numeric(1));
        let b = map.inbound_request(P1, numeric(1));
        assert_ne!(a, b, "two backends with id 1 must not collide");
        fn inbound_project(raw: &str) -> &str {
            raw.strip_prefix("hapx/backend/")
                .expect("namespaced client id")
                .split('/')
                .next()
                .expect("project index")
        }
        assert_eq!(inbound_project(&raw_id(&a)), "0");
        assert_eq!(inbound_project(&raw_id(&b)), "1");

        // The same backend emitting the same id again still gets a fresh id.
        let a2 = map.inbound_request(P0, numeric(1));
        assert_ne!(a, a2);

        // Responses restore each backend's own id.
        assert_eq!(map.inbound_response(&a), Some((P0, numeric(1))));
        assert_eq!(map.inbound_response(&b), Some((P1, numeric(1))));
        assert_eq!(map.inbound_response(&a), None);
    }

    #[test]
    fn tokens_map_and_unmap_per_project() {
        let mut map = IdMap::new();
        let first = map.map_token(P0, &json!("symbols"));
        let second = map.map_token(P0, &json!("symbols"));
        assert_eq!(first, second, "mapping the same token twice is stable");
        assert!(matches!(&first, Value::String(s) if s.starts_with("hapx/progress/0/")));

        // The same token on another project gets its own namespace.
        let other = map.map_token(P1, &json!("symbols"));
        assert_ne!(first, other, "projects must never share a mapped token");
        assert!(matches!(&other, Value::String(s) if s.starts_with("hapx/progress/1/")));

        // A different token for the same project is distinct too.
        let third = map.map_token(P0, &json!("progress"));
        assert_ne!(first, third);

        // Unmapping restores the original token.
        assert_eq!(map.unmap_token(&first), Some((P0, json!("symbols"))));
        assert_eq!(map.unmap_token(&other), Some((P1, json!("symbols"))));
        assert_eq!(map.unmap_token(&third), Some((P0, json!("progress"))));

        // Unknown or already-consumed tokens are None.
        assert_eq!(map.unmap_token(&first), None);
        assert_eq!(map.unmap_token(&json!("unknown")), None);
        assert_eq!(
            map.token_row_count(),
            0,
            "a released token leaves no forward row behind"
        );

        // A released identity is never handed out again: a late client action
        // on the old token must not route into the new work-done stream.
        let recreated = map.map_token(P0, &json!("symbols"));
        assert_ne!(recreated, first, "a released token is not reissued");
        assert_eq!(map.unmap_token(&first), None);
        assert_eq!(map.unmap_token(&recreated), Some((P0, json!("symbols"))));

        // Non-string tokens keep their JSON type on the way back: an integer
        // token and the string that spells it are distinct both ways.
        let num = map.map_token(P0, &json!(50));
        assert_eq!(map.unmap_token(&num), Some((P0, json!(50))));
        let text = map.map_token(P0, &json!("50"));
        assert_ne!(text, num, "50 and \"50\" must not share an identity");
        assert_eq!(map.unmap_token(&text), Some((P0, json!("50"))));
    }

    #[test]
    fn a_thousand_complete_token_lifecycles_return_to_the_baseline() {
        let mut map = IdMap::new();
        assert_eq!(map.token_row_count(), 0, "the baseline is empty");

        for index in 0..1000 {
            let token = json!(format!("work-done-{index}"));
            let begin = map.map_token(P0, &token);
            // The whole stream keeps one client-visible identity.
            assert_eq!(map.map_token(P0, &token), begin, "report token {index}");
            assert_eq!(map.map_token(P0, &token), begin, "second report {index}");
            assert_eq!(
                map.unmap_token(&begin),
                Some((P0, token.clone())),
                "end releases token {index}"
            );
        }

        assert_eq!(
            map.token_row_count(),
            0,
            "1000 begin/report/end lifecycles must not retain a single row, \
             without waiting for the backend to exit"
        );

        // A duplicate end of an already-released token changes nothing: the
        // identity is re-created, released once, and a repeated release is a
        // no-op that leaves no orphan row behind.
        let token = json!("work-done-7");
        let mapped = map.map_token(P0, &token);
        assert_ne!(
            mapped,
            json!("hapx/progress/0/7"),
            "the released identity is not reissued"
        );
        assert_eq!(map.token_row_count(), 2, "one live mapping, two rows");
        assert_eq!(map.unmap_token(&mapped), Some((P0, token)));
        assert_eq!(map.unmap_token(&mapped), None, "a repeated end is a no-op");
        assert_eq!(map.token_row_count(), 0, "no orphan row after a repeat end");
    }

    #[test]
    fn token_types_round_trip_and_same_named_tokens_stay_isolated() {
        let mut map = IdMap::new();
        for token in [
            json!(50),
            json!("50"),
            json!(null),
            json!(true),
            json!([1, 2]),
        ] {
            let mapped = map.map_token(P0, &token);
            assert!(mapped.is_string(), "the client-visible token is a string");
            assert_eq!(
                map.unmap_token(&mapped),
                Some((P0, token.clone())),
                "token {token} must round-trip with its JSON type"
            );
        }
        assert_eq!(map.token_row_count(), 0);

        // The same token on two projects is two independent mappings, and
        // releasing one leaves the other usable.
        let a = map.map_token(P0, &json!(50));
        let b = map.map_token(P1, &json!(50));
        assert_ne!(a, b, "projects never share a mapped token");
        assert_eq!(map.resolve_token(&a), Some((P0, json!(50))));
        assert_eq!(map.resolve_token(&b), Some((P1, json!(50))));
        assert!(
            map.resolve_token(&a).is_some(),
            "resolving never consumes the mapping"
        );
        assert_eq!(map.unmap_token(&a), Some((P0, json!(50))));
        assert_eq!(map.unmap_token(&b), Some((P1, json!(50))));
        assert_eq!(map.token_row_count(), 0);
    }

    #[test]
    fn a_finished_request_releases_its_partial_result_token() {
        let mut map = IdMap::new();
        let client_id = numeric(21);
        let ids = map.register(
            client_id.clone(),
            "workspace/symbol",
            vec![P0, P1],
            Some(Aggregation::Concat),
        );
        map.track_partial_result(&client_id, json!("partial"));
        // Both backends report on the token the client asked for.
        map.map_token(P0, &json!("partial"));
        map.map_token(P1, &json!("partial"));
        assert_eq!(map.token_row_count(), 4);

        // The request finishes: the partial-result mappings go with it.
        let (project, backend_id) = ids[0].clone();
        let first = map.backend_response(
            project,
            &backend_id,
            ok_response(backend_id.clone(), json!([])),
        );
        assert!(matches!(first, ResponseOutcome::StillPending));
        let (project, backend_id) = ids[1].clone();
        let second = map.backend_response(
            project,
            &backend_id,
            ok_response(backend_id.clone(), json!([])),
        );
        assert!(matches!(second, ResponseOutcome::Complete { .. }));
        assert_eq!(
            map.token_row_count(),
            0,
            "a completed request releases its partial-result token"
        );

        // A cancelled request releases them only when it actually finishes:
        // the response that ends it is what removes the rows.
        let client_id = numeric(22);
        let ids = map.register(
            client_id.clone(),
            "workspace/symbol",
            vec![P0],
            Some(Aggregation::Concat),
        );
        map.track_partial_result(&client_id, json!("cancelled"));
        let mapped = map.map_token(P0, &json!("cancelled"));
        map.mark_cancelled(&client_id);
        assert_eq!(
            map.resolve_token(&mapped),
            Some((P0, json!("cancelled"))),
            "cancelling must not break a mapping the backend may still use"
        );
        let (project, backend_id) = ids[0].clone();
        let outcome = map.backend_response(
            project,
            &backend_id,
            ok_response(backend_id.clone(), json!(null)),
        );
        assert!(matches!(outcome, ResponseOutcome::Complete { .. }));
        assert_eq!(map.token_row_count(), 0);
    }

    #[test]
    fn a_backend_exit_releases_only_its_own_token_rows() {
        let mut map = IdMap::new();
        let a = map.map_token(P0, &json!(50));
        let b = map.map_token(P1, &json!("50"));
        map.inbound_request(P0, numeric(1));
        map.inbound_request(P1, numeric(1));
        assert_eq!(map.token_row_count(), 4);

        map.project_exited(P0);

        assert_eq!(map.token_row_count(), 2, "only project 1 keeps its rows");
        assert_eq!(map.unmap_token(&a), None);
        assert_eq!(map.unmap_token(&b), Some((P1, json!("50"))));
        assert_eq!(
            map.token_row_count(),
            0,
            "the surviving project's rows are the only ones left"
        );
    }

    #[test]
    fn project_exited_fails_only_its_requests() {
        let mut map = IdMap::new();
        let died_req = map.register(string_id("a"), "textDocument/hover", vec![P0], None);
        let survivor = map.register(string_id("b"), "workspace/symbol", vec![P1], None);
        let spanning = map.register(
            string_id("c"),
            "workspace/applyEdit",
            vec![P0, P1],
            Some(Aggregation::MergeEdits),
        );

        let in0 = map.inbound_request(P0, numeric(1));
        let in1 = map.inbound_request(P1, numeric(1));
        let t0 = map.map_token(P0, &json!("tok"));
        let t1 = map.map_token(P1, &json!("tok"));

        let failed = map.project_exited(P0);
        assert_eq!(failed.len(), 2, "only requests touching project 0 fail");
        let hover = failed
            .iter()
            .find(|f| f.client_id == string_id("a"))
            .expect("the single-target request fails");
        let apply = failed
            .iter()
            .find(|f| f.client_id == string_id("c"))
            .expect("the spanning request fails");
        assert_eq!(hover.method, "textDocument/hover");
        assert_eq!(apply.method, "workspace/applyEdit");
        for f in &failed {
            assert_eq!(f.message, "backend for project 0 is no longer available");
        }

        // The other project's request survives and still responds.
        let (p1, b1) = survivor[0].clone();
        let outcome = map.backend_response(p1, &b1, ok_response(b1.clone(), json!("ok")));
        let response = assert_relay(outcome, &string_id("b"));
        assert!(response.response_result.is_ok());

        // Responses to the failed requests' ids match nothing.
        let (p0, b_died) = died_req[0].clone();
        let late = map.backend_response(p0, &b_died, ok_response(b_died.clone(), json!(null)));
        assert!(matches!(late, ResponseOutcome::Unknown));
        let (p1s, b_span) = spanning[1].clone();
        let late = map.backend_response(p1s, &b_span, ok_response(b_span.clone(), json!(null)));
        assert!(
            matches!(late, ResponseOutcome::Unknown),
            "a failed request must be fully removed, got {late:?}"
        );

        // Inbound and token mappings for the dead project are gone.
        assert_eq!(map.inbound_response(&in0), None);
        assert_eq!(map.inbound_response(&in1), Some((P1, numeric(1))));
        assert_eq!(map.unmap_token(&t0), None);
        assert_eq!(map.unmap_token(&t1), Some((P1, json!("tok"))));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        /// Arbitrary mixtures of single-target and broadcast registers,
        /// answered in a seed-chosen order: backend ids are never reused and
        /// every broadcast completes exactly once, in target order.
        #[test]
        fn interleaved_sequences_produce_unique_ids_and_one_complete(
            registers in prop::collection::vec(prop::collection::vec(0..2usize, 1..3), 1..4),
            response_seed in any::<u64>(),
        ) {
            let mut map = IdMap::new();
            // (client id, aggregation, expected responses in target order)
            let mut requests: Vec<(RequestId, Option<Aggregation>, Vec<Value>)> = Vec::new();
            // (project, backend id, response value index, request index)
            let mut all_ids: Vec<(ProjectId, RequestId, usize, usize)> = Vec::new();
            let mut value_seq = 0usize;

            for (req_index, raw_targets) in registers.iter().enumerate() {
                let mut targets = Vec::new();
                for &project in raw_targets {
                    let project = ProjectId(project);
                    if !targets.contains(&project) {
                        targets.push(project);
                    }
                }
                let aggregation = (targets.len() > 1).then_some(Aggregation::AwaitAll);
                let client_id = string_id(&format!("client-{req_index}"));
                let target_count = targets.len();
                let ids = map.register(
                    client_id.clone(),
                    "workspace/symbol",
                    targets,
                    aggregation,
                );
                assert_eq!(ids.len(), target_count, "one backend id per target");
                let mut expected = Vec::new();
                for (project, backend_id) in ids {
                    expected.push(json!(value_seq));
                    all_ids.push((project, backend_id, value_seq, req_index));
                    value_seq += 1;
                }
                requests.push((client_id, aggregation, expected));
            }

            // No external id is ever reused.
            let mut seen: HashSet<RequestId> = HashSet::new();
            for (_, backend_id, _, _) in &all_ids {
                assert!(
                    seen.insert(backend_id.clone()),
                    "duplicate backend id {backend_id}"
                );
                assert!(
                    raw_id(backend_id).starts_with("hapx/req/"),
                    "unexpected backend id {backend_id}"
                );
            }

            // Answer everything in a seed-chosen order.
            let order = seeded_shuffle(response_seed, all_ids.len());
            let mut completes = 0usize;
            let mut relays = 0usize;
            for &position in &order {
                let (project, backend_id, value_idx, req_index) = all_ids[position].clone();
                let outcome = map.backend_response(
                    project,
                    &backend_id,
                    ok_response(backend_id.clone(), json!(value_idx)),
                );
                match outcome {
                    ResponseOutcome::Complete {
                        client_id,
                        aggregation,
                        responses,
                    } => {
                        completes += 1;
                        assert_eq!(client_id, requests[req_index].0);
                        assert_eq!(aggregation, Aggregation::AwaitAll);
                        assert_eq!(
                            responses,
                            requests[req_index].2,
                            "responses must follow target order"
                        );
                    }
                    ResponseOutcome::Relay { client_id, response } => {
                        relays += 1;
                        assert_eq!(client_id, requests[req_index].0);
                        match response.response_result {
                            Ok(value) => assert_eq!(value, json!(value_idx)),
                            Err(e) => panic!("unexpected error {}", e.message),
                        }
                    }
                    ResponseOutcome::StillPending => {}
                    ResponseOutcome::Unknown => panic!("a fresh response matched no request"),
                    ResponseOutcome::Failed { .. } => panic!("no backend error in this scenario"),
                }
            }

            let broadcasts = requests
                .iter()
                .filter(|(_, aggregation, _)| aggregation.is_some())
                .count();
            assert_eq!(
                completes,
                broadcasts,
                "every broadcast completes exactly once"
            );
            assert_eq!(relays, requests.len() - broadcasts);
        }

        /// Any numeric or string client id round-trips through
        /// `register`/`backend_response`.
        #[test]
        fn arbitrary_ids_round_trip(
            ids in prop::collection::hash_set(any_request_id(), 1..5),
        ) {
            let mut map = IdMap::new();
            for client_id in ids {
                let ids = map.register(client_id.clone(), "textDocument/hover", vec![P0], None);
                let (project, backend_id) = ids[0].clone();
                let outcome = map.backend_response(
                    project,
                    &backend_id,
                    ok_response(backend_id.clone(), json!("ok")),
                );
                let response = assert_relay(outcome, &client_id);
                match response.response_result {
                    Ok(value) => assert_eq!(value, json!("ok")),
                    Err(e) => panic!("unexpected error {}", e.message),
                }
            }
        }
    }
}
