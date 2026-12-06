//! The record shapes the recorder writes.
//!
//! Every function here is pure: it builds the event-specific half of one JSONL
//! line and nothing else. The recorder itself stamps the envelope
//! (`schema`, `seq`, `session`, `time`, `elapsed_ms`) and the sink
//! (`scope`, `project`, `project_root`, `backend`), so a caller cannot forget
//! them and two callers cannot disagree about them.
//!
//! Field reference (documented for readers of a trace file, not just for this
//! module) is in `docs/arkts-lsp.md` §"Protocol trace".

use serde_json::{Map, Value, json};

/// Which way a message is travelling, from the LSP session's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The client sent it: the editor towards the server.
    ClientToServer,
    /// The server sent it: towards the client.
    ServerToClient,
}

impl Direction {
    /// The wire spelling of this direction.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::ClientToServer => "client_to_server",
            Direction::ServerToClient => "server_to_client",
        }
    }
}

/// Which transport boundary observed the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// The connection to the LSP client (an editor).
    Client,
    /// One backend process the broker spawned for a project.
    Backend,
}

impl Boundary {
    /// The wire spelling of this boundary.
    pub fn as_str(self) -> &'static str {
        match self {
            Boundary::Client => "client",
            Boundary::Backend => "backend",
        }
    }
}

/// What happened to an outbound message.
///
/// The record is written **after** the send returned, so the attempt is
/// implicit in the record's existence and the outcome is explicit: no attempt
/// is ever recorded as successful before it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The transport accepted the message.
    Sent,
    /// The transport refused it (closed channel, broken pipe, failed write).
    Failed,
}

impl Outcome {
    /// The wire spelling of this outcome.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Sent => "sent",
            Outcome::Failed => "failed",
        }
    }
}

/// How one broker message relates to the identifiers the broker rewrote.
///
/// The broker is the only component that rewrites request ids (a client id in,
/// a namespaced backend id out, and back again), so a trace that cannot join
/// the two sides of a rewrite cannot be used to diagnose routing. Every field
/// is optional: a notification has no id at all, and a message the broker
/// dropped before rewriting has only the client's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Correlation {
    /// The request id the client used, as the wire carries it (a number or a
    /// string).
    pub client_id: Option<Value>,
    /// The request id the broker sent to the backend, in the same shape.
    pub backend_id: Option<Value>,
    /// The progress token the broker namespaced, exactly as the client sees
    /// it (a number or a string), when the message carried one.
    pub token: Option<serde_json::Value>,
}

impl Correlation {
    /// A correlation carrying only the client's id.
    pub fn client(client_id: Value) -> Correlation {
        Correlation {
            client_id: Some(client_id),
            ..Correlation::default()
        }
    }

    /// The `correlation` object, or `None` when nothing is known.
    pub fn to_value(&self) -> Option<Value> {
        let mut object = Map::new();
        if let Some(client_id) = &self.client_id {
            object.insert("client_id".to_owned(), client_id.clone());
        }
        if let Some(backend_id) = &self.backend_id {
            object.insert("backend_id".to_owned(), backend_id.clone());
        }
        if let Some(token) = &self.token {
            object.insert("token".to_owned(), token.clone());
        }
        (!object.is_empty()).then_some(Value::Object(object))
    }
}

/// One JSON-RPC identifier as the wire carries it: a number or a string,
/// never the library's debug spelling (which quotes a string id to distinguish
/// it from a numeric one).
pub fn id_value(id: &lsp_server::RequestId) -> Value {
    serde_json::to_value(id).unwrap_or(Value::Null)
}

/// The wire form of one message: the exact JSON object
/// [`lsp_server::Message::write`] frames.
///
/// `lsp_server` serialises its `Message` untagged and adds `jsonrpc` at the
/// write site, so `to_value` alone is not the wire object. Recording the wire
/// object — rather than the library's Rust shape — is what makes a trace line
/// comparable, byte for byte, with a captured frame.
pub fn wire<T: serde::Serialize + ?Sized>(message: &T) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Value::Object(object) = &mut value {
        object.insert("jsonrpc".to_owned(), json!("2.0"));
    }
    value
}

/// A message observed at a boundary: `{"event":"message", ...}`.
pub fn message(direction: Direction, boundary: Boundary, message: &Value) -> Map<String, Value> {
    let mut fields = base(direction, boundary);
    fields.insert("event".to_owned(), json!("message"));
    fields.insert("message".to_owned(), message.clone());
    fields
}

/// An outbound message and what the transport did with it:
/// `{"event":"send","outcome":"sent"|"failed", ...}`.
pub fn send(
    direction: Direction,
    boundary: Boundary,
    message: &Value,
    outcome: Outcome,
) -> Map<String, Value> {
    let mut fields = base(direction, boundary);
    fields.insert("event".to_owned(), json!("send"));
    fields.insert("outcome".to_owned(), json!(outcome.as_str()));
    fields.insert("message".to_owned(), message.clone());
    fields
}

/// A request-lifecycle stage observed **inside** the server:
/// `{"event":"stage","stage":...,"request":...,"method":...,"revision":...,"queue_depth":...}`.
///
/// Together with the wire records these bracket one request's journey:
/// `receive` is the client_to_server message record, `prepare` is stamped when
/// the state owner has captured the snapshot the answer will run over,
/// `enqueued` when the job has reached the task pool, `start` when a worker
/// picks it up, `compute_end` when the answer (or its refusal) exists,
/// `serialize_start`/`serialize_end` around the response projection and its
/// handoff to the transport (not the wire JSON encoding; the transport's
/// `send` record is the write), and `write` is that server_to_client send
/// record.
/// `publish_start`/`publish_end` and `index_observe_start`/`index_observe_end`
/// are background session stages with no request id. The correlation fields
/// (`request`, `method`, `revision`, `queue_depth`) are what let an offline
/// report reassemble the stages of one request and attribute a latency to a
/// phase instead of the whole server window.
///
/// The stage name is a closed vocabulary owned by the request path; a
/// caller-supplied string is deliberately not validated here, so the record
/// stays pure.
pub fn stage(
    stage: &str,
    id: &Value,
    method: &str,
    revision: u64,
    queue_depth: usize,
) -> Map<String, Value> {
    stage_with_context(
        stage,
        id,
        &StageContext {
            method,
            revision,
            queue_depth,
            class: None,
            temperature: None,
            gate: None,
        },
    )
}

/// The correlation/classification fields every stage record carries.
pub struct StageContext<'a> {
    pub method: &'a str,
    pub revision: u64,
    pub queue_depth: usize,
    pub class: Option<&'a str>,
    pub temperature: Option<&'a str>,
    /// The request's cold-gate class (`local` / `static-specifier` /
    /// `dynamic-specifier` / `project`), when the capability has one; `None`
    /// for records that are not a gated request's stage.
    pub gate: Option<&'a str>,
}

/// A stage record that also names the request class and the temperature the
/// stage ran in.
///
/// `class` is `interactive` or `background`; `temperature` is `cold` when the
/// state owner still owed project preparation at the request's entry (a build
/// was in flight or the published input table was incomplete) and `hot`
/// otherwise. The two dimensions are the ones the staged report groups by; the
/// values are supplied by the request path, which is the only place that knows
/// them, and recorded verbatim like every other stage field.
pub fn stage_with_context(
    stage: &str,
    id: &Value,
    context: &StageContext<'_>,
) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("event".to_owned(), json!("stage"));
    fields.insert("stage".to_owned(), json!(stage));
    fields.insert("request".to_owned(), id.clone());
    fields.insert("method".to_owned(), json!(context.method));
    fields.insert("revision".to_owned(), json!(context.revision));
    fields.insert("queue_depth".to_owned(), json!(context.queue_depth));
    if let Some(class) = context.class {
        fields.insert("class".to_owned(), json!(class));
    }
    if let Some(temperature) = context.temperature {
        fields.insert("temperature".to_owned(), json!(temperature));
    }
    if let Some(gate) = context.gate {
        fields.insert("gate".to_owned(), json!(gate));
    }
    fields
}

/// A stage record carrying its own measured duration.
///
/// `lock_wait` is nested inside one worker's compute, so its span cannot be
/// derived from the file's start/end ordering; the duration travels with the
/// record and is attributed to the same request/class/temperature as the
/// enclosing stages.
pub fn stage_elapsed(
    stage: &str,
    id: &Value,
    context: &StageContext<'_>,
    elapsed_us: u64,
) -> Map<String, Value> {
    let mut fields = stage_with_context(stage, id, context);
    fields.insert("elapsed_us".to_owned(), json!(elapsed_us));
    fields
}

/// A frame the peer sent that could not be decoded.
///
/// Only the bounded error text is recorded. The raw bytes are deliberately not
/// captured: a malformed frame is not a protocol message, the caller already
/// reports it on stderr, and capturing arbitrary bytes would turn the trace
/// into a packet dump (an explicit non-goal of the feature).
pub fn bad_frame(boundary: Boundary, error: &str, limit: usize) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("event".to_owned(), json!("bad_frame"));
    fields.insert("boundary".to_owned(), json!(boundary.as_str()));
    fields.insert("error".to_owned(), json!(bounded(error, limit)));
    fields
}

/// The peer's input stream ended: `{"event":"stream_closed","reason":...}`.
///
/// `reason` is one of `eof`, `exit`, `reader_error` or `transport_closed`, so a
/// trace ends with evidence instead of simply stopping.
pub fn stream_closed(boundary: Boundary, reason: &str) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("event".to_owned(), json!("stream_closed"));
    fields.insert("boundary".to_owned(), json!(boundary.as_str()));
    fields.insert("reason".to_owned(), json!(reason));
    fields
}

fn base(direction: Direction, boundary: Boundary) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("direction".to_owned(), json!(direction.as_str()));
    fields.insert("boundary".to_owned(), json!(boundary.as_str()));
    fields
}

/// `text` shortened to at most `limit` bytes on a character boundary.
///
/// A shortened value ends in `...`, which is what tells a reader that the
/// error message was longer than the recorder kept. A `limit` below four bytes
/// still yields at most `limit` bytes.
pub fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    if limit <= 3 {
        return ".".repeat(limit);
    }
    let mut end = limit - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_matches_the_framed_json_object() {
        let request = lsp_server::Message::Request(lsp_server::Request::new(
            lsp_server::RequestId::from(7),
            "textDocument/hover".to_owned(),
            json!({ "textDocument": { "uri": "file:///w/app/entry/main.ets" } }),
        ));
        let mut framed = Vec::new();
        request.write(&mut framed).expect("framed");
        let framed = String::from_utf8(framed).expect("UTF-8");
        let body = framed.split_once("\r\n\r\n").expect("a header separator").1;
        assert_eq!(wire(&request), serde_json::from_str::<Value>(body).unwrap());
        assert_eq!(wire(&request)["jsonrpc"], json!("2.0"));
        assert_eq!(wire(&request)["method"], json!("textDocument/hover"));

        let notification = lsp_server::Message::Notification(lsp_server::Notification::new(
            "exit".to_owned(),
            Value::Null,
        ));
        // `lsp_server` skips null notification params, and `wire` mirrors it
        // exactly rather than inventing a member the wire object never has.
        assert_eq!(
            wire(&notification),
            json!({ "jsonrpc": "2.0", "method": "exit" })
        );
    }

    #[test]
    fn message_and_send_carry_direction_boundary_and_body() {
        let body = json!({ "jsonrpc": "2.0", "method": "initialize" });

        let observed = message(Direction::ClientToServer, Boundary::Client, &body);
        assert_eq!(observed["event"], json!("message"));
        assert_eq!(observed["direction"], json!("client_to_server"));
        assert_eq!(observed["boundary"], json!("client"));
        assert_eq!(observed["message"], body);

        let sent = send(
            Direction::ServerToClient,
            Boundary::Backend,
            &body,
            Outcome::Sent,
        );
        assert_eq!(sent["event"], json!("send"));
        assert_eq!(sent["direction"], json!("server_to_client"));
        assert_eq!(sent["boundary"], json!("backend"));
        assert_eq!(sent["outcome"], json!("sent"));

        let failed = send(
            Direction::ClientToServer,
            Boundary::Backend,
            &body,
            Outcome::Failed,
        );
        assert_eq!(failed["outcome"], json!("failed"));
    }

    #[test]
    fn stage_record_carries_the_closed_vocabulary_and_correlation_fields() {
        let fields = stage("enqueued", &json!(7), "textDocument/definition", 42, 3);
        assert_eq!(fields["event"], json!("stage"));
        assert_eq!(fields["stage"], json!("enqueued"));
        assert_eq!(fields["request"], json!(7));
        assert_eq!(fields["method"], json!("textDocument/definition"));
        assert_eq!(fields["revision"], json!(42));
        assert_eq!(fields["queue_depth"], json!(3));
        for key in [
            "event",
            "stage",
            "request",
            "method",
            "revision",
            "queue_depth",
        ] {
            assert!(
                fields.contains_key(key),
                "a stage record must carry `{key}`: the offline report joins the four \
                 stages of one request on it ( , finding D3)"
            );
        }
        assert_eq!(fields.len(), 6, "and nothing else: {fields:#?}");
    }

    #[test]
    fn bad_frame_records_only_bounded_error_text() {
        let error = "x".repeat(500);
        let fields = bad_frame(Boundary::Client, &error, 40);
        let recorded = fields["error"].as_str().expect("a string");
        assert_eq!(recorded.len(), 40);
        assert!(recorded.ends_with("..."));
        assert_eq!(fields["event"], json!("bad_frame"));
    }

    #[test]
    fn bounded_never_splits_a_character() {
        let text = "错误发生在这里，消息比较长";
        let shortened = bounded(text, 12);
        assert!(shortened.len() <= 12);
        assert!(shortened.ends_with("..."));
        assert_eq!(bounded("short", 12), "short");
        assert_eq!(bounded("anything", 0), "");
        assert_eq!(bounded("anything", 3), "...");
    }

    #[test]
    fn correlation_omits_unknown_identifiers() {
        assert_eq!(Correlation::default().to_value(), None);
        let value = Correlation {
            client_id: Some(json!(1)),
            backend_id: Some(json!("hapx/req/0")),
            token: None,
        }
        .to_value()
        .expect("a value");
        assert_eq!(value, json!({ "client_id": 1, "backend_id": "hapx/req/0" }));
        assert_eq!(
            Correlation::client(json!(7)).to_value(),
            Some(json!({ "client_id": 7 }))
        );
        assert_eq!(
            Correlation::client(id_value(&lsp_server::RequestId::from(7))).to_value(),
            Some(json!({ "client_id": 7 }))
        );
        assert_eq!(
            id_value(&lsp_server::RequestId::from("7".to_owned())),
            json!("7")
        );
    }

    #[test]
    fn stream_closed_names_the_boundary_and_the_reason() {
        let fields = stream_closed(Boundary::Client, "eof");
        assert_eq!(fields["event"], json!("stream_closed"));
        assert_eq!(fields["boundary"], json!("client"));
        assert_eq!(fields["reason"], json!("eof"));
    }
}
