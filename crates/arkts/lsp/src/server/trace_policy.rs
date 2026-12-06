//! The session's client-controlled protocol trace policy.
//!
//! LSP 3.17 lets a client change how much execution trace a server reports with
//! `$/setTrace` (`off`, `messages`, `verbose`). This module is the session's
//! single source of truth for that decision: every trace line the server emits
//! goes through [`TracePolicy::emit`], which selects the channel and the
//! verbosity in one place instead of at each call site.
//!
//! # Channels
//!
//! * **Unset** — the client has not sent `$/setTrace`. The historical channel is
//!   kept: the line is a `window/logMessage` at the severity the caller chose.
//!   This is the only state that changes nothing for an existing client.
//! * **Off** — no trace line is emitted. Protocol error **responses** and
//!   `window/showMessage` are not trace, so they are unaffected.
//! * **Messages** — the line is a `$/logTrace` notification without `verbose`.
//! * **Verbose** — the same `$/logTrace` line carries a bounded `verbose`
//!   companion (severity and trace sequence); it never adds source text,
//!   credentials or filesystem paths beyond what the line itself carries.
//!
//! A malformed `$/setTrace` is a notification error with no response channel:
//! [`TracePolicy::report_invalid`] sends one bounded `window/logMessage`
//! warning, even while the policy is `off`, and leaves the current policy
//! unchanged.
//!
//! # Not here
//!
//! The policy lives in the server layer and is never read by analysis or
//! feature code. Those layers return their observations; the server decides
//! whether and how they are traced.

use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

use crossbeam_channel::Sender;
use lsp_server::{Message, Notification};
use lsp_types::{LogMessageParams, LogTraceParams, MessageType};

/// The method the server sends a trace line on when the client asked for one.
pub(super) const LOG_TRACE_METHOD: &str = "$/logTrace";

/// The historical client log channel, shared with the metrics sink so the
/// server keeps one spelling of the method it logs on.
pub(super) const LOG_MESSAGE_METHOD: &str = crate::metrics::summary::LOG_MESSAGE_METHOD;

/// How many characters one trace line may carry.
///
/// Traces echo client-derived text (a URI, an import specifier that became a
/// path, a provider's message) and the input cap allows 64 MiB per file, so an
/// unbounded line would be an unsolicited message rather than a log line. A
/// bounded line keeps the start — the method, the document and the reason — and
/// reports what it elided.
pub(super) const TRACE_CHARACTER_LIMIT: usize = 1024;

/// How many characters of a malformed `$/setTrace` value the warning echoes.
///
/// The value is client-controlled and can be arbitrarily large; the warning is
/// a diagnosis, not a copy of it.
const INVALID_VALUE_CHARACTER_LIMIT: usize = 80;

/// The trace verbosity one session is in.
///
/// [`Unset`](TraceLevel::Unset) is deliberately not the protocol's default
/// `off`: it is "the client has not spoken yet", which keeps the historical
/// `window/logMessage` channel. An explicit `off` follows the specification and
/// silences trace output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceLevel {
    /// No `$/setTrace` has been received; keep the historical log channel.
    #[default]
    Unset,
    /// The client asked for no trace.
    Off,
    /// The client asked for trace lines without the `verbose` detail.
    Messages,
    /// The client asked for trace lines with the `verbose` detail.
    Verbose,
}

impl TraceLevel {
    /// Read a `$/setTrace` notification's params.
    ///
    /// Only `params.value` is read, and only as a string: a `$/setTrace` frame
    /// is as large as the client sends, so the parse must not clone the whole
    /// params value just to discard it. The comparison is against the three
    /// standard spellings; anything else keeps a bounded rendering of the
    /// offending value for the one warning the caller sends.
    pub fn from_params(params: &serde_json::Value) -> Result<TraceLevel, InvalidTraceValue> {
        let level = match params.get("value").and_then(serde_json::Value::as_str) {
            Some("off") => Some(TraceLevel::Off),
            Some("messages") => Some(TraceLevel::Messages),
            Some("verbose") => Some(TraceLevel::Verbose),
            _ => None,
        };
        level.ok_or_else(|| InvalidTraceValue {
            received: received_value(params),
        })
    }

    /// The standard wire spelling, or `None` for the unset state.
    ///
    /// The broker uses this to replay the last accepted level to a backend
    /// session after its `initialized` handshake; the native server never sends
    /// `$/setTrace` to a client.
    pub fn wire_value(self) -> Option<&'static str> {
        match self {
            TraceLevel::Unset => None,
            TraceLevel::Off => Some("off"),
            TraceLevel::Messages => Some("messages"),
            TraceLevel::Verbose => Some("verbose"),
        }
    }
}

/// A `$/setTrace` whose value is not one of the three standard levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTraceValue {
    /// A bounded rendering of `params.value`, or why it is not a string.
    received: String,
}

impl InvalidTraceValue {
    /// The one bounded warning a malformed `$/setTrace` produces.
    ///
    /// It names the accepted values and the received one, and states that the
    /// session's policy did not change: a client that sent a bad value must be
    /// able to tell "ignored" from "applied".
    pub fn notice(&self) -> String {
        format!(
            "ignored $/setTrace: the value must be \"off\", \"messages\" or \"verbose\"; the \
             session's trace policy is unchanged ({})",
            self.received
        )
    }
}

/// `params.value` rendered for the warning, bounded in characters.
fn received_value(params: &serde_json::Value) -> String {
    match params.get("value") {
        None => "the params carry no `value`".to_owned(),
        Some(serde_json::Value::String(value)) => {
            format!(
                "received `{}`",
                bounded(value, INVALID_VALUE_CHARACTER_LIMIT)
            )
        }
        Some(_) => "the value is not a string".to_owned(),
    }
}

/// The session's shareable trace policy handle.
///
/// Cloning is cheap and deliberate: the request pool's workers and the startup
/// warmup keep a handle, and the state owner can change the level under them.
/// A line emitted after a change follows the new level; a line already being
/// framed follows the level it read, which is the only ordering a
/// single-producer channel can promise.
#[derive(Clone)]
pub(super) struct TracePolicy {
    level: Arc<AtomicU8>,
    sequence: Arc<AtomicU64>,
    sender: Sender<Message>,
}

impl TracePolicy {
    /// A session that has not received `$/setTrace` yet.
    pub(super) fn new(sender: Sender<Message>) -> TracePolicy {
        TracePolicy {
            level: Arc::new(AtomicU8::new(level_code(TraceLevel::Unset))),
            sequence: Arc::new(AtomicU64::new(0)),
            sender,
        }
    }

    /// Apply one standard level.
    pub(super) fn set(&self, level: TraceLevel) {
        self.level.store(level_code(level), Ordering::Release);
    }

    /// The level in force. Exposed for the loop's tests, not for call sites:
    /// every call site emits through [`TracePolicy::emit`].
    #[cfg(test)]
    pub(super) fn level(&self) -> TraceLevel {
        level_from_code(self.level.load(Ordering::Acquire))
    }

    /// Emit one trace line at `severity`.
    ///
    /// `Unset` keeps the historical `window/logMessage`; `Off` drops the line;
    /// the two explicit trace levels send `$/logTrace`. The text is bounded
    /// before it is put on the wire, whichever channel is chosen.
    pub(super) fn emit(&self, severity: MessageType, message: String) {
        let message = bounded(&message, TRACE_CHARACTER_LIMIT);
        match level_from_code(self.level.load(Ordering::Acquire)) {
            TraceLevel::Unset => self.log_message(severity, message),
            TraceLevel::Off => {}
            TraceLevel::Messages => self.log_trace(message, None),
            TraceLevel::Verbose => {
                let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
                self.log_trace(
                    message,
                    Some(format!(
                        "severity={}; sequence={sequence}",
                        severity_label(severity)
                    )),
                );
            }
        }
    }

    /// Emit a necessary user error, outside the trace policy.
    ///
    /// A dropped notification has no protocol error response, so this
    /// `window/logMessage` is the client's only feedback that its document was
    /// refused or that the server and client no longer agree. It is **not**
    /// trace: `off` does not suppress it, and it never moves to `$/logTrace`.
    /// Only conditions that leave the session needing client action (an input
    /// past the limit, a desynchronised document) use this channel; ordinary
    /// traces keep [`TracePolicy::emit`].
    pub(super) fn emit_user_error(&self, message: String) {
        self.log_message(
            MessageType::WARNING,
            bounded(&message, TRACE_CHARACTER_LIMIT),
        );
    }

    /// Report a malformed `$/setTrace` even while trace output is off.
    ///
    /// A notification has no response, so this is the client's only evidence
    /// that its level was rejected; suppressing it under `off` would make a
    /// client believe a value it never set is in force.
    pub(super) fn report_invalid(&self, error: &InvalidTraceValue) {
        self.log_message(
            MessageType::WARNING,
            bounded(&error.notice(), TRACE_CHARACTER_LIMIT),
        );
    }

    fn log_message(&self, severity: MessageType, message: String) {
        let params = LogMessageParams {
            typ: severity,
            message,
        };
        self.send(Notification::new(LOG_MESSAGE_METHOD.to_owned(), params));
    }

    fn log_trace(&self, message: String, verbose: Option<String>) {
        let params = LogTraceParams { message, verbose };
        self.send(Notification::new(LOG_TRACE_METHOD.to_owned(), params));
    }

    fn send(&self, notification: Notification) {
        // Fire-and-forget: a closed channel means the client is gone and the
        // session is about to observe the same thing. A trace is never worth
        // failing the session for.
        let _ = self.sender.send(Message::Notification(notification));
    }
}

/// The wire-level label for a severity in the `verbose` companion.
fn severity_label(severity: MessageType) -> &'static str {
    match severity {
        MessageType::ERROR => "error",
        MessageType::WARNING => "warning",
        MessageType::INFO => "info",
        MessageType::LOG => "log",
        _ => "unknown",
    }
}

fn level_code(level: TraceLevel) -> u8 {
    match level {
        TraceLevel::Unset => 0,
        TraceLevel::Off => 1,
        TraceLevel::Messages => 2,
        TraceLevel::Verbose => 3,
    }
}

fn level_from_code(code: u8) -> TraceLevel {
    match code {
        1 => TraceLevel::Off,
        2 => TraceLevel::Messages,
        3 => TraceLevel::Verbose,
        _ => TraceLevel::Unset,
    }
}

/// `text` cut to at most `limit` characters, including the elision marker.
///
/// The marker is what makes a truncated value honest: a reader cannot tell a
/// short path from a truncated one otherwise, and a trace that silently drops
/// the end of a path reads like a complete answer. The limit is a hard wire
/// bound: the marker's own length is part of it, so a line the client receives
/// never exceeds `limit` characters.
pub(super) fn bounded(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    // The elided count is part of the marker, so its digit count decides how
    // much text fits. The marker length stabilises after at most one iteration
    // for realistic limits; the loop makes the bound exact rather than a
    // limit-plus-suffix approximation.
    let mut keep = limit;
    loop {
        let elided = total.saturating_sub(keep);
        let marker = format!("... [{elided} more characters, truncated]");
        let next = limit.saturating_sub(marker.chars().count());
        if next == keep {
            let prefix: String = text.chars().take(keep).collect();
            return format!("{prefix}{marker}");
        }
        keep = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> (TracePolicy, crossbeam_channel::Receiver<Message>) {
        let (sender, receiver) = crossbeam_channel::unbounded();
        (TracePolicy::new(sender), receiver)
    }

    fn next(receiver: &crossbeam_channel::Receiver<Message>) -> Message {
        receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the policy emitted one message")
    }

    #[test]
    fn levels_parse_the_three_standard_values() {
        for (value, expected) in [
            ("off", TraceLevel::Off),
            ("messages", TraceLevel::Messages),
            ("verbose", TraceLevel::Verbose),
        ] {
            assert_eq!(
                TraceLevel::from_params(&serde_json::json!({ "value": value })),
                Ok(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn an_unknown_or_missing_value_is_rejected_with_a_bounded_notice() {
        let long = "x".repeat(INVALID_VALUE_CHARACTER_LIMIT * 4);
        for params in [
            serde_json::json!({ "value": "all" }),
            serde_json::json!({ "value": long }),
            serde_json::json!({ "value": 3 }),
            serde_json::json!({}),
        ] {
            let error = TraceLevel::from_params(&params).expect_err("not a standard value");
            let notice = error.notice();
            assert!(notice.len() <= TRACE_CHARACTER_LIMIT, "{notice}");
            assert!(notice.contains("$/setTrace"), "{notice}");
            assert!(notice.contains("unchanged"), "{notice}");
        }
        assert!(
            !TraceLevel::from_params(&serde_json::json!({ "value": "x".repeat(1000) }))
                .unwrap_err()
                .notice()
                .contains(&"x".repeat(INVALID_VALUE_CHARACTER_LIMIT * 2)),
            "the received value is bounded"
        );
    }

    #[test]
    fn unset_keeps_the_historical_window_log_message() {
        let (policy, receiver) = policy();
        policy.emit(MessageType::WARNING, "a trace".to_owned());
        match next(&receiver) {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "window/logMessage");
                let params: LogMessageParams =
                    serde_json::from_value(notification.params).expect("logMessage params");
                assert_eq!(params.typ, MessageType::WARNING);
                assert_eq!(params.message, "a trace");
            }
            other => panic!("expected window/logMessage, got {other:?}"),
        }
    }

    #[test]
    fn off_emits_nothing_but_an_invalid_value_is_still_reported() {
        let (policy, receiver) = policy();
        policy.set(TraceLevel::Off);
        policy.emit(MessageType::WARNING, "a trace".to_owned());
        assert!(receiver.try_recv().is_err(), "off emitted a trace");

        let error = TraceLevel::from_params(&serde_json::json!({ "value": "all" })).unwrap_err();
        policy.report_invalid(&error);
        match next(&receiver) {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "window/logMessage");
                let params: LogMessageParams =
                    serde_json::from_value(notification.params).expect("logMessage params");
                assert_eq!(params.typ, MessageType::WARNING);
                assert!(params.message.contains("ignored $/setTrace"));
            }
            other => panic!("expected the invalid-value warning, got {other:?}"),
        }
    }

    #[test]
    fn a_user_error_survives_off_and_all_trace_levels() {
        for level in [
            TraceLevel::Off,
            TraceLevel::Messages,
            TraceLevel::Verbose,
            TraceLevel::Unset,
        ] {
            let (policy, receiver) = policy();
            policy.set(level);
            policy.emit_user_error("a necessary user error".to_owned());
            match next(&receiver) {
                Message::Notification(notification) => {
                    assert_eq!(
                        notification.method, "window/logMessage",
                        "a user error is not trace at {level:?}"
                    );
                    let params: LogMessageParams =
                        serde_json::from_value(notification.params).expect("logMessage params");
                    assert_eq!(params.typ, MessageType::WARNING);
                    assert_eq!(params.message, "a necessary user error");
                }
                other => panic!("expected window/logMessage, got {other:?}"),
            }
        }
    }

    #[test]
    fn messages_send_log_trace_without_verbose() {
        let (policy, receiver) = policy();
        policy.set(TraceLevel::Messages);
        policy.emit(MessageType::WARNING, "a trace".to_owned());
        match next(&receiver) {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "$/logTrace");
                let params: LogTraceParams =
                    serde_json::from_value(notification.params).expect("logTrace params");
                assert_eq!(params.message, "a trace");
                assert_eq!(params.verbose, None);
            }
            other => panic!("expected $/logTrace, got {other:?}"),
        }
    }

    #[test]
    fn verbose_sends_log_trace_with_a_bounded_companion() {
        let (policy, receiver) = policy();
        policy.set(TraceLevel::Verbose);
        policy.emit(MessageType::LOG, "a trace".to_owned());
        match next(&receiver) {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "$/logTrace");
                let params: LogTraceParams =
                    serde_json::from_value(notification.params).expect("logTrace params");
                assert_eq!(params.message, "a trace");
                let verbose = params.verbose.expect("verbose companion");
                assert!(verbose.contains("severity=log"), "{verbose}");
                assert!(verbose.contains("sequence=1"), "{verbose}");
            }
            other => panic!("expected $/logTrace, got {other:?}"),
        }
    }

    #[test]
    fn the_text_is_bounded_on_every_channel() {
        let long = "y".repeat(TRACE_CHARACTER_LIMIT * 2);
        for level in [TraceLevel::Unset, TraceLevel::Messages, TraceLevel::Verbose] {
            let (policy, receiver) = policy();
            policy.set(level);
            policy.emit(MessageType::WARNING, long.clone());
            let Message::Notification(notification) = next(&receiver) else {
                panic!("expected a notification");
            };
            let text: String = match notification.method.as_str() {
                "window/logMessage" => {
                    serde_json::from_value::<LogMessageParams>(notification.params)
                        .expect("logMessage params")
                        .message
                }
                "$/logTrace" => {
                    serde_json::from_value::<LogTraceParams>(notification.params)
                        .expect("logTrace params")
                        .message
                }
                method => panic!("unexpected channel {method}"),
            };
            assert_eq!(
                text.chars().count(),
                TRACE_CHARACTER_LIMIT,
                "the wire line is hard-bounded at the character limit"
            );
            assert!(text.ends_with("characters, truncated]"), "{text}");
        }
    }

    #[test]
    fn the_bound_is_exact_across_marker_digit_widths() {
        for extra in [
            1,
            TRACE_CHARACTER_LIMIT,
            TRACE_CHARACTER_LIMIT * 1000,
            87_654_321,
        ] {
            let text = "z".repeat(TRACE_CHARACTER_LIMIT + extra);
            let bounded = bounded(&text, TRACE_CHARACTER_LIMIT);
            assert_eq!(
                bounded.chars().count(),
                TRACE_CHARACTER_LIMIT,
                "extra={extra}"
            );
            assert!(bounded.contains("more characters, truncated]"), "{bounded}");
        }
    }

    #[test]
    fn a_repeated_level_is_idempotent() {
        let (policy, receiver) = policy();
        policy.set(TraceLevel::Verbose);
        policy.set(TraceLevel::Verbose);
        assert_eq!(policy.level(), TraceLevel::Verbose);
        policy.emit(MessageType::WARNING, "one".to_owned());
        assert!(matches!(next(&receiver), Message::Notification(_)));
        assert!(
            receiver.try_recv().is_err(),
            "a repeated set emitted a line"
        );
    }
}
