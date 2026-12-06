//! Production per-request terminal counters.
//!
//! The debug trace report classifies requests offline; a release session has no
//! trace. This meter is the always-compiled, bounded counterpart: it counts the
//! terminal class of every answered request by method, keeps the in-flight set
//! so an unanswered request stays visible at a snapshot, and never counts a
//! cancellation, a stale refusal or an error as a success.
//!
//! # Bounded cardinality
//!
//! The bucket key is the request method, not client-controlled data. Once the
//! meter holds [`MAX_METHODS`] buckets, further methods fold into `other`, so a
//! peer cannot grow the map without bound by inventing methods (the dispatch
//! table refuses unknown methods anyway; this is a second bound at the
//! observation).
//!
//! # The success rule
//!
//! Only `complete` and `partial` are successes. `partial` is a completion
//! answer's explicit `isIncomplete`; every JSON-RPC error is mapped to
//! `cancelled`/`server_cancelled`/`stale`/`error` by code, and an in-flight id
//! is reported as `unanswered`. A fast refusal is therefore never a fast
//! success.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::metrics::contract::RequestOutcomeReading;
use lsp_server::{RequestId, Response};

/// The maximum distinct method buckets the meter retains.
pub(super) const MAX_METHODS: usize = 128;

const OTHER: &str = "other";
const UNATTRIBUTED: &str = "unattributed";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    complete: u64,
    partial: u64,
    cancelled: u64,
    server_cancelled: u64,
    stale: u64,
    errors: u64,
}

impl Counts {
    fn add(&mut self, class: Class) {
        match class {
            Class::Complete => self.complete += 1,
            Class::Partial => self.partial += 1,
            Class::Cancelled => self.cancelled += 1,
            Class::ServerCancelled => self.server_cancelled += 1,
            Class::Stale => self.stale += 1,
            Class::Error => self.errors += 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Complete,
    Partial,
    Cancelled,
    ServerCancelled,
    Stale,
    Error,
}

/// One session's request-outcome meter. Cheap to clone via `Arc`.
pub(super) struct OutcomeMeter {
    inner: Mutex<Meter>,
}

impl OutcomeMeter {
    pub(super) fn new() -> Arc<OutcomeMeter> {
        Arc::new(OutcomeMeter {
            inner: Mutex::new(Meter::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Meter> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note that a client request entered the session.
    ///
    /// `id` is the JSON-RPC id; a repeated registration of the same id is
    /// idempotent (a re-normalised request must not create a second in-flight
    /// entry).
    pub(super) fn start(&self, id: &RequestId, method: &str) {
        let mut meter = self.lock();
        meter
            .in_flight
            .entry(id.clone())
            .or_insert_with(|| method.to_owned());
    }

    /// Classify one terminal response.
    ///
    /// A response for an id the meter never saw is still counted, under the
    /// method the caller supplied or `unattributed`; it is never dropped
    /// silently.
    pub(super) fn finish(&self, response: &Response, method: Option<&str>, class: Option<&str>) {
        let outcome = classify(response);
        let mut meter = self.lock();
        let method = meter
            .in_flight
            .remove(&response.id)
            .or_else(|| method.map(str::to_owned))
            .unwrap_or_else(|| UNATTRIBUTED.to_owned());
        let key = meter.bucket(&method, class.unwrap_or("unknown"));
        meter.counts.entry(key).or_default().add(outcome);
    }

    /// The current bounded reading, sorted by method.
    ///
    /// `unanswered` is the in-flight count at this instant; it is a gauge, not
    /// an incrementing total, so two snapshots with the same outstanding
    /// requests report the same number.
    pub(super) fn snapshot(&self) -> Vec<RequestOutcomeReading> {
        let meter = self.lock();
        let mut rows: BTreeMap<(String, String), RequestOutcomeReading> = BTreeMap::new();
        for ((method, class), counts) in &meter.counts {
            rows.insert(
                (method.clone(), class.clone()),
                RequestOutcomeReading {
                    method: method.clone(),
                    class: class.clone(),
                    complete: counts.complete,
                    partial: counts.partial,
                    cancelled: counts.cancelled,
                    server_cancelled: counts.server_cancelled,
                    stale: counts.stale,
                    errors: counts.errors,
                    unanswered: 0,
                },
            );
        }
        for method in meter.in_flight.values() {
            let key = (method.clone(), "unknown".to_owned());
            rows.entry(key)
                .or_insert_with(|| RequestOutcomeReading {
                    method: method.clone(),
                    class: "unknown".to_owned(),
                    ..RequestOutcomeReading::default()
                })
                .unanswered += 1;
        }
        rows.into_values().collect()
    }
}

#[derive(Default)]
struct Meter {
    counts: BTreeMap<(String, String), Counts>,
    in_flight: HashMap<RequestId, String>,
}

impl Meter {
    /// The bucket for `method`, folding beyond [`MAX_METHODS`] into `other`.
    fn bucket(&mut self, method: &str, class: &str) -> (String, String) {
        let method = if method.is_empty() {
            UNATTRIBUTED
        } else {
            method
        };
        let class = if class.is_empty() { "unknown" } else { class };
        let key = (method.to_owned(), class.to_owned());
        if self.counts.contains_key(&key) {
            return key;
        }
        if self.counts.len() >= MAX_METHODS {
            return (OTHER.to_owned(), class.to_owned());
        }
        key
    }
}

/// The terminal class of one response.
fn classify(response: &Response) -> Class {
    match &response.response_result {
        Ok(value) => {
            if value
                .get("isIncomplete")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                Class::Partial
            } else {
                Class::Complete
            }
        }
        Err(error) => match error.code {
            // The LSP reserved codes: the client asked, the server refused the
            // work, or an input moved under the answer.
            -32800 => Class::Cancelled,
            -32802 => Class::ServerCancelled,
            -32801 => Class::Stale,
            _ => Class::Error,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_server::ResponseError;
    use serde_json::json;

    fn error(code: i32, message: &str) -> ResponseError {
        ResponseError {
            code,
            message: message.to_owned(),
            data: None,
        }
    }

    fn response(id: i32, result: Result<serde_json::Value, ResponseError>) -> Response {
        Response {
            id: RequestId::from(id),
            response_result: result,
        }
    }

    fn reading<'a>(rows: &'a [RequestOutcomeReading], method: &str) -> &'a RequestOutcomeReading {
        rows.iter()
            .find(|row| row.method == method)
            .unwrap_or_else(|| panic!("a {method} row: {rows:#?}"))
    }

    #[test]
    fn every_terminal_class_is_counted_and_only_successes_are_successes() {
        let meter = OutcomeMeter::new();
        for (id, method, response) in [
            (
                1,
                "textDocument/completion",
                response(1, Ok(json!({"items": []}))),
            ),
            (
                2,
                "textDocument/completion",
                response(2, Ok(json!({"isIncomplete": true, "items": []}))),
            ),
            (
                3,
                "textDocument/hover",
                response(3, Err(error(-32800, "cancelled"))),
            ),
            (
                4,
                "textDocument/hover",
                response(4, Err(error(-32802, "server cancelled"))),
            ),
            (
                5,
                "textDocument/definition",
                response(5, Err(error(-32801, "stale"))),
            ),
            (
                6,
                "textDocument/definition",
                response(6, Err(error(-32603, "error"))),
            ),
        ] {
            meter.start(&RequestId::from(id), method);
            meter.finish(&response, Some(method), Some("interactive"));
        }
        meter.start(&RequestId::from(7), "textDocument/references");
        let rows = meter.snapshot();
        let completion = reading(&rows, "textDocument/completion");
        assert_eq!((completion.complete, completion.partial), (1, 1));
        let hover = reading(&rows, "textDocument/hover");
        assert_eq!((hover.cancelled, hover.server_cancelled), (1, 1));
        let definition = reading(&rows, "textDocument/definition");
        assert_eq!((definition.stale, definition.errors), (1, 1));
        let references = reading(&rows, "textDocument/references");
        assert_eq!(references.unanswered, 1);
        assert_eq!(references.complete + references.partial, 0);
    }

    #[test]
    fn the_method_cardinality_is_bounded() {
        let meter = OutcomeMeter::new();
        for i in 0..(MAX_METHODS + 10) {
            let method = format!("test/method{i}");
            meter.start(&RequestId::from(i as i32), &method);
            meter.finish(
                &response(i as i32, Ok(json!(null))),
                Some(&method),
                Some("interactive"),
            );
        }
        let rows = meter.snapshot();
        assert!(
            rows.len() <= MAX_METHODS + 1,
            "bounded buckets: {}",
            rows.len()
        );
        assert!(
            rows.iter().any(|row| row.method == OTHER),
            "the overflow folds into `other`"
        );
    }

    #[test]
    fn a_repeated_start_is_idempotent() {
        let meter = OutcomeMeter::new();
        let id = RequestId::from(9);
        meter.start(&id, "textDocument/hover");
        meter.start(&id, "textDocument/hover");
        assert_eq!(meter.snapshot()[0].unanswered, 1);
        meter.finish(&response(9, Ok(json!(null))), None, None);
        let rows = meter.snapshot();
        assert_eq!(rows[0].complete, 1);
        assert_eq!(rows[0].unanswered, 0);
    }

    #[test]
    fn a_response_never_seen_by_start_is_attributed_not_dropped() {
        let meter = OutcomeMeter::new();
        meter.finish(&response(10, Ok(json!(null))), Some("unknown/method"), None);
        let rows = meter.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].method, "unknown/method");
        assert_eq!(rows[0].complete, 1);
    }

    #[test]
    fn the_reading_serializes_with_every_count() {
        let value = serde_json::to_value(RequestOutcomeReading {
            method: "textDocument/hover".to_owned(),
            class: "interactive".to_owned(),
            complete: 1,
            partial: 2,
            cancelled: 3,
            server_cancelled: 4,
            stale: 5,
            errors: 6,
            unanswered: 7,
        })
        .expect("serialize");
        assert_eq!(value["method"], json!("textDocument/hover"));
        assert_eq!(value["server_cancelled"], json!(4));
    }
}
