//! Reading the debug protocol trace into the two server clocks.
//!
//! The editor end-to-end clock is the client's own send → response-read time.
//! The other two clocks asks for live on the **server** side and only
//! a debug build records them: `hapx` writes one JSONL record per protocol
//! event when `--lsp-trace-dir` is passed. This module is the one parser from
//! those records to a per-request bracket:
//!
//! * [`Bracket::receive_to_write_ms`] — the protocol clock: the request arrived
//!   to its response being written, including the queue wait;
//! * [`Bracket::compute_ms`] — the server compute clock: the handler started to
//!   it finished.
//!
//! A release binary records no trace, so every bracket is `None` and the report
//! says the clock is unavailable — never zero. The parser is pure over the
//! records' text, so a unit test can pin the arithmetic without a server.
//!
//! Requests are correlated by the JSON-RPC id. The harness that uses this
//! assigns one globally unique id per request, so one id maps to one bracket.
//!
//! # From request id to capability
//!
//! The trace records the **method**, and a method is not a capability: five
//! completion kinds share `textDocument/completion` and four navigation kinds
//! share `textDocument/definition`, so filing every bracket under its method
//! would attribute a member-completion latency to scope completion (and a
//! references run's seconds to hover, if methods were bucketed loosely). The
//! harness therefore records what each id it sent was **for**
//! ([`RequestIndex::record`]), and [`join`] attributes each bracket to exactly
//! that capability.
//!
//! A bracket whose id the harness never recorded — another client's request, a
//! trace from a different run, an id the recorder dropped — is **not** guessed
//! from its method. It is returned in [`Joined::unattributed`] with the method
//! the trace saw, so a report can say "N brackets of method M are unattributed"
//! instead of silently folding them into a capability that might be wrong.
//! The join never fabricates an attribution.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::interaction_slo::Capability;

/// One request's stage bracket, in the trace's own session-clock milliseconds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bracket {
    /// The JSON-RPC method the request carried, so a consumer can attribute the
    /// bracket to a capability instead of guessing.
    pub method: Option<String>,
    /// The request was received.
    pub receive: Option<f64>,
    /// The state-owner half finished and the snapshot the answer runs over
    /// exists.
    pub prepare: Option<f64>,
    /// The job reached the request pool.
    pub enqueued: Option<f64>,
    /// The handler started (after queueing/preparation).
    pub start: Option<f64>,
    /// The handler finished computing.
    pub compute_end: Option<f64>,
    /// The response projection started.
    pub serialize_start: Option<f64>,
    /// The response was handed to the transport.
    pub serialize_end: Option<f64>,
    /// The response was written.
    pub write: Option<f64>,
    /// `interactive` or `background`, from the stage records.
    pub class: Option<String>,
    /// `cold` or `hot`, from the stage records.
    pub temperature: Option<String>,
    /// The trace session this bracket came from: the per-session file identity
    /// Two sessions may reuse a request id, so a report
    /// must never merge their brackets.
    pub session: Option<String>,
    /// The project sink the records were attributed to, when the trace carried
    /// one (`_session-common` for unowned messages).
    pub project: Option<String>,
    /// The response's JSON-RPC error code, when the server answered with one.
    pub error_code: Option<i64>,
    /// Whether the server answered at all (a `send` record for this id).
    pub answered: bool,
    /// Whether the answer is a legal partial answer (completion's
    /// `isIncomplete`).
    pub partial: bool,
}

impl Bracket {
    /// The protocol clock: receive → write.
    pub fn receive_to_write_ms(&self) -> Option<f64> {
        match (self.receive, self.write) {
            (Some(receive), Some(write)) if write >= receive => Some(write - receive),
            _ => None,
        }
    }

    /// The server compute clock: handler start → compute end.
    pub fn compute_ms(&self) -> Option<f64> {
        match (self.start, self.compute_end) {
            (Some(start), Some(end)) if end >= start => Some(end - start),
            _ => None,
        }
    }
}

/// Parse every `*.jsonl` below `root` (one nested directory level, which is
/// where a session puts its per-run file) into id-keyed brackets.
///
/// This is the **harness** entry point: the SLO bench assigns one globally
/// unique request id per request, so merging a root's files is safe there. The
/// staged report does **not** use this merge: two sessions may reuse an id, so
/// [`stage_report`] parses each file separately and keeps the session identity.
pub fn parse_trace(root: &Path) -> BTreeMap<String, Bracket> {
    let mut brackets: BTreeMap<String, Bracket> = BTreeMap::new();
    for file in trace_files(root) {
        let (session, project, mut file_brackets) = parse_trace_file(&file);
        for bracket in file_brackets.values_mut() {
            bracket.session = Some(session.clone());
            bracket.project = project.clone();
        }
        for (id, bracket) in file_brackets {
            let entry = brackets.entry(id).or_default();
            if bracket.method.is_some() {
                entry.method = bracket.method;
            }
            if bracket.receive.is_some() {
                entry.receive = bracket.receive;
            }
            if bracket.start.is_some() {
                entry.start = bracket.start;
            }
            if bracket.prepare.is_some() {
                entry.prepare = bracket.prepare;
            }
            if bracket.enqueued.is_some() {
                entry.enqueued = bracket.enqueued;
            }
            if bracket.compute_end.is_some() {
                entry.compute_end = bracket.compute_end;
            }
            if bracket.serialize_start.is_some() {
                entry.serialize_start = bracket.serialize_start;
            }
            if bracket.serialize_end.is_some() {
                entry.serialize_end = bracket.serialize_end;
            }
            if bracket.write.is_some() {
                entry.write = bracket.write;
            }
            if bracket.class.is_some() {
                entry.class = bracket.class;
            }
            if bracket.temperature.is_some() {
                entry.temperature = bracket.temperature;
            }
            if bracket.session.is_some() {
                entry.session = bracket.session;
            }
            if bracket.project.is_some() {
                entry.project = bracket.project;
            }
            if bracket.error_code.is_some() {
                entry.error_code = bracket.error_code;
            }
            if bracket.answered {
                entry.answered = true;
            }
            if bracket.partial {
                entry.partial = true;
            }
        }
    }
    brackets
}

/// Parse one session file into id-keyed brackets, plus the session/project
/// identity every line of it carries.
pub fn parse_trace_file(file: &Path) -> (String, Option<String>, BTreeMap<String, Bracket>) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return (
            file.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("unknown")
                .to_owned(),
            None,
            BTreeMap::new(),
        );
    };
    let session = first_string(&text, "session").unwrap_or_else(|| {
        file.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_owned()
    });
    let project = first_string(&text, "project");
    let mut brackets: BTreeMap<String, Bracket> = BTreeMap::new();
    for line in text.lines() {
        if let Some((id, bracket)) = parse_line(line) {
            let entry = brackets.entry(id).or_default();
            if bracket.method.is_some() {
                entry.method = bracket.method;
            }
            if bracket.receive.is_some() {
                entry.receive = bracket.receive;
            }
            if bracket.start.is_some() {
                entry.start = bracket.start;
            }
            if bracket.prepare.is_some() {
                entry.prepare = bracket.prepare;
            }
            if bracket.enqueued.is_some() {
                entry.enqueued = bracket.enqueued;
            }
            if bracket.compute_end.is_some() {
                entry.compute_end = bracket.compute_end;
            }
            if bracket.serialize_start.is_some() {
                entry.serialize_start = bracket.serialize_start;
            }
            if bracket.serialize_end.is_some() {
                entry.serialize_end = bracket.serialize_end;
            }
            if bracket.write.is_some() {
                entry.write = bracket.write;
            }
            if bracket.class.is_some() {
                entry.class = bracket.class;
            }
            if bracket.temperature.is_some() {
                entry.temperature = bracket.temperature;
            }
            if bracket.error_code.is_some() {
                entry.error_code = bracket.error_code;
            }
            if bracket.answered {
                entry.answered = true;
            }
            if bracket.partial {
                entry.partial = true;
            }
        }
    }
    (session, project, brackets)
}

/// The first `field` string a trace file carries, so one file's identity is one
/// value rather than a per-line guess.
fn first_string(text: &str, field: &str) -> Option<String> {
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(value) = record.get(field).and_then(Value::as_str) {
            return Some(value.to_owned());
        }
    }
    None
}

/// Parse one trace record into `(request id, one-field bracket)`.
///
/// A record that is not a request event, or whose elapsed time is missing, is
/// not a bracket: it contributes nothing rather than a guessed timestamp.
pub fn parse_line(line: &str) -> Option<(String, Bracket)> {
    let record: Value = serde_json::from_str(line).ok()?;
    let elapsed = record.get("elapsed_ms").and_then(Value::as_f64)?;
    let event = record.get("event").and_then(Value::as_str)?;
    let direction = record.get("direction").and_then(Value::as_str);
    match event {
        "message" if direction == Some("client_to_server") => {
            let message = record
                .get("message")
                .filter(|message| message.get("method").is_some())?;
            let id = message.get("id")?;
            Some((
                id_key(id),
                Bracket {
                    method: message
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    receive: Some(elapsed),
                    ..Bracket::default()
                },
            ))
        }
        "send" if direction == Some("server_to_client") => {
            let message = record.get("message")?;
            let id = message.get("id")?;
            let error_code = message
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_i64);
            let partial = message
                .get("result")
                .and_then(|result| result.get("isIncomplete"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // A server→client **request** also carries an id, but it is not a
            // terminal answer to a client request. Only `result`/`error` makes
            // this id answered.
            let answered = message.get("result").is_some() || message.get("error").is_some();
            Some((
                id_key(id),
                Bracket {
                    write: Some(elapsed),
                    error_code,
                    answered,
                    partial,
                    ..Bracket::default()
                },
            ))
        }
        "stage" => {
            let request = record.get("request")?;
            let class = record
                .get("class")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let temperature = record
                .get("temperature")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let stage = record.get("stage").and_then(Value::as_str)?;
            let bracket = match stage {
                "prepare" => Some(Bracket {
                    prepare: Some(elapsed),
                    ..Bracket::default()
                }),
                "enqueued" => Some(Bracket {
                    enqueued: Some(elapsed),
                    ..Bracket::default()
                }),
                "start" => Some(Bracket {
                    start: Some(elapsed),
                    ..Bracket::default()
                }),
                "compute_end" => Some(Bracket {
                    compute_end: Some(elapsed),
                    ..Bracket::default()
                }),
                "serialize_start" => Some(Bracket {
                    serialize_start: Some(elapsed),
                    ..Bracket::default()
                }),
                "serialize_end" => Some(Bracket {
                    serialize_end: Some(elapsed),
                    ..Bracket::default()
                }),
                _ => None,
            }?;
            Some((
                id_key(request),
                Bracket {
                    class,
                    temperature,
                    ..bracket
                },
            ))
        }
        _ => None,
    }
}

/// A JSON-RPC id as a map key: a string id stays itself, a numeric one is its
/// decimal text.
fn id_key(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Why a trace bracket has no capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnattributedReason {
    /// The harness never recorded this id.
    NotRecorded,
    /// The harness recorded this id twice with different capabilities, which
    /// means its workload index is wrong; the id is not attributed rather than
    /// attributed to whichever record happened last.
    Conflicting {
        /// The capability recorded first.
        first: Capability,
        /// The capability that disagreed with it.
        second: Capability,
    },
}

impl UnattributedReason {
    /// One diagnosable line.
    pub fn message(&self) -> String {
        match self {
            UnattributedReason::NotRecorded => {
                "the harness did not record this request id, so its capability is unknown"
                    .to_owned()
            }
            UnattributedReason::Conflicting { first, second } => format!(
                "the harness recorded this request id for both {} and {}",
                first.name(),
                second.name()
            ),
        }
    }
}

/// One bracket the join refused to attribute.
#[derive(Debug, Clone, PartialEq)]
pub struct Unattributed {
    /// The JSON-RPC id the trace carried.
    pub id: String,
    /// The method the trace observed, when it recorded one. Carried for
    /// diagnosis only: the method is deliberately never used to guess a
    /// capability.
    pub method: Option<String>,
    /// Why no capability owns this bracket.
    pub reason: UnattributedReason,
}

/// The harness-side request-id → capability index.
///
/// One entry per request the harness sent, keyed by the same id the trace
/// carries. It is a plain map so a report can be rebuilt without the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestIndex {
    by_id: BTreeMap<String, Capability>,
    conflicts: BTreeMap<String, (Capability, Capability)>,
}

impl RequestIndex {
    /// An empty index.
    pub fn new() -> RequestIndex {
        RequestIndex::default()
    }

    /// Record that `id` was sent for `capability`.
    ///
    /// Returns `false` when the id was already recorded for a **different**
    /// capability: the conflict is retained, and the id is attributed to
    /// neither, so a harness bug reddens the join instead of quietly picking
    /// one. Recording the same pair twice is idempotent.
    pub fn record(&mut self, id: impl Into<String>, capability: Capability) -> bool {
        let id = id.into();
        match self.by_id.get(&id) {
            None => {
                self.by_id.insert(id, capability);
                true
            }
            Some(existing) if *existing == capability => true,
            Some(existing) => {
                self.conflicts.entry(id).or_insert((*existing, capability));
                false
            }
        }
    }

    /// How many distinct ids the index holds (conflicting ones included).
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Whether the index holds no id.
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// The capability recorded for one id, if any.
    pub fn capability_of(&self, id: &str) -> Option<Capability> {
        self.by_id.get(id).copied()
    }

    /// Ids recorded more than once with different capabilities.
    pub fn conflicts(&self) -> impl Iterator<Item = (&String, (Capability, Capability))> {
        self.conflicts.iter().map(|(id, pair)| (id, *pair))
    }
}

/// The result of joining an index with a parsed trace.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Joined {
    /// Brackets by capability, each with the request id it came from, in id
    /// order. A capability with no bracket is absent, not empty.
    pub by_capability: BTreeMap<Capability, Vec<(String, Bracket)>>,
    /// Brackets no recorded id attributes.
    pub unattributed: Vec<Unattributed>,
    /// Ids the harness recorded that the trace does not contain: a request that
    /// never reached the server, or a record the trace dropped. Listed so a
    /// report cannot claim a capability was measured from a bracket it lacks.
    pub missing: Vec<String>,
}

impl Joined {
    /// The brackets attributed to one capability.
    pub fn brackets(&self, capability: Capability) -> &[(String, Bracket)] {
        self.by_capability
            .get(&capability)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Every capability the trace measured at least one bracket for.
    pub fn measured(&self) -> impl Iterator<Item = Capability> + '_ {
        self.by_capability.keys().copied()
    }

    /// How many brackets were attributed.
    pub fn attributed_count(&self) -> usize {
        self.by_capability.values().map(Vec::len).sum()
    }

    /// Whether every parsed bracket was attributed.
    pub fn is_complete(&self) -> bool {
        self.unattributed.is_empty() && self.missing.is_empty()
    }
}

/// Attribute every bracket to the capability the harness sent it for.
///
/// Ids are matched exactly as the trace keys them (a string id as itself, a
/// numeric one as its decimal text). Anything else is [`Joined::unattributed`].
pub fn join(index: &RequestIndex, brackets: &BTreeMap<String, Bracket>) -> Joined {
    let mut joined = Joined::default();
    for (conflict_id, (first, second)) in index.conflicts() {
        // A conflicting id is listed even when the trace has no bracket for it:
        // the harness's workload index is wrong either way.
        if brackets.contains_key(conflict_id) {
            joined.unattributed.push(Unattributed {
                id: conflict_id.clone(),
                method: brackets
                    .get(conflict_id)
                    .and_then(|bracket| bracket.method.clone()),
                reason: UnattributedReason::Conflicting { first, second },
            });
        }
    }
    for (id, bracket) in brackets {
        if index.conflicts.contains_key(id) {
            continue;
        }
        match index.capability_of(id) {
            Some(capability) => joined
                .by_capability
                .entry(capability)
                .or_default()
                .push((id.clone(), bracket.clone())),
            None => joined.unattributed.push(Unattributed {
                id: id.clone(),
                method: bracket.method.clone(),
                reason: UnattributedReason::NotRecorded,
            }),
        }
    }
    joined.missing = index
        .by_id
        .keys()
        .filter(|id| !brackets.contains_key(*id))
        .cloned()
        .collect();
    joined
}

/// [`parse_trace`] and [`join`] in one call.
pub fn join_trace(root: &Path, index: &RequestIndex) -> Joined {
    join(index, &parse_trace(root))
}

/// The request-path stage a [`StagePercentiles`] row describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Receive → the awaited snapshot exists on the state owner.
    Prepare,
    /// The state-owner half → the job reached the pool.
    Enqueue,
    /// The job waited in the pool before a worker took it.
    QueueWait,
    /// The worker computed the answer.
    Compute,
    /// The response was projected and handed to the transport. This is not the
    /// wire JSON encoding (the transport's `send` record is the write): the
    /// span includes the channel handoff and its backpressure.
    Serialize,
    /// The transport encoded and wrote the frame.
    Write,
    /// A terminal project publication.
    Publish,
    /// A persistent-index observation (background work).
    IndexObservation,
    /// A request-attributed wait on a production lock, nested inside compute.
    LockWait,
    /// A replaced-generation reclaim on the reclaimer thread.
    Reclaim,
    /// An AnalysisHost generation drop on the retirement dropper thread.
    HostRetire,
}

impl Stage {
    /// The stable spelling shared with the trace.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Prepare => "prepare",
            Stage::Enqueue => "enqueue",
            Stage::QueueWait => "queue_wait",
            Stage::Compute => "compute",
            Stage::Serialize => "serialize",
            Stage::Write => "write",
            Stage::Publish => "publish",
            Stage::IndexObservation => "index_observe",
            Stage::LockWait => "lock_wait",
            Stage::Reclaim => "reclaim",
            Stage::HostRetire => "host_retire",
        }
    }
}

/// One stage's observed distribution for one class and temperature.
///
/// A series exists only when the trace contained the records the stage is
/// derived from. A build with no observer produces no row, never a zero: a
/// missing stage is an unmeasured stage, not a fast one.
#[derive(Debug, Clone, PartialEq)]
pub struct StagePercentiles {
    /// Which stage this row describes.
    pub stage: Stage,
    /// The trace session the samples came from.
    pub session: String,
    /// The project sink the records were attributed to, if any.
    pub project: Option<String>,
    /// `interactive`, `background`, or `unknown` when the record did not say.
    pub class: String,
    /// `cold`, `hot`, or `unknown`.
    pub temperature: String,
    /// Samples behind the row.
    pub count: usize,
    /// Nearest-rank P50, in trace-clock milliseconds.
    pub p50_ms: Option<f64>,
    /// Nearest-rank P95.
    pub p95_ms: Option<f64>,
    /// Nearest-rank P99.
    pub p99_ms: Option<f64>,
    /// The largest sample.
    pub max_ms: Option<f64>,
}

/// The staged report: one row per (`stage`, `class`, `temperature`) that the
/// trace actually observed.
///
/// Request-scoped stages come from the per-request bracket (`parse_trace`):
/// `prepare` is receive→prepare, `enqueue` prepare→enqueued, `queue_wait`
/// enqueued→start, `compute` start→compute_end, `serialize`
/// serialize_start→serialize_end and `write` serialize_end→write. Session
/// stages (`publish`, `index_observe`) pair their `_start`/`_end` records in
/// file order.
///
/// The report groups exactly the dimensions the issue names — by request class
/// and by cold/hot state — and leaves the numeric verdicts to /.
pub fn stage_report(root: &Path) -> Vec<StagePercentiles> {
    use crate::interaction_slo::nearest_rank;

    type Key = (String, Option<String>, Stage, String, String);
    let mut samples: std::collections::BTreeMap<Key, Vec<f64>> = std::collections::BTreeMap::new();
    let dimensions = |class: Option<&String>, temperature: Option<&String>| {
        (
            class.cloned().unwrap_or_else(|| "unknown".to_owned()),
            temperature.cloned().unwrap_or_else(|| "unknown".to_owned()),
        )
    };
    // One trace file is one session. The report must never merge two files: a
    // request id is only unique inside a session, so merging would overwrite an
    // interactive/hot cell with a background/cold one.
    for file in trace_files(root) {
        let (session, project, brackets) = parse_trace_file(&file);
        for bracket in brackets.values() {
            let (class, temperature) =
                dimensions(bracket.class.as_ref(), bracket.temperature.as_ref());
            let span = |from: Option<f64>, to: Option<f64>| match (from, to) {
                (Some(from), Some(to)) if to >= from => Some(to - from),
                _ => None,
            };
            let stages = [
                (Stage::Prepare, span(bracket.receive, bracket.prepare)),
                (Stage::Enqueue, span(bracket.prepare, bracket.enqueued)),
                (Stage::QueueWait, span(bracket.enqueued, bracket.start)),
                (Stage::Compute, span(bracket.start, bracket.compute_end)),
                (
                    Stage::Serialize,
                    span(bracket.serialize_start, bracket.serialize_end),
                ),
                (Stage::Write, span(bracket.serialize_end, bracket.write)),
            ];
            for (stage, duration) in stages {
                if let Some(duration) = duration {
                    samples
                        .entry((
                            session.clone(),
                            project.clone(),
                            stage,
                            class.clone(),
                            temperature.clone(),
                        ))
                        .or_default()
                        .push(duration);
                }
            }
        }
        for (stage, class, temperature, duration) in session_stage_spans_in_file(&file) {
            samples
                .entry((
                    session.clone(),
                    project.clone(),
                    stage,
                    class.unwrap_or_else(|| "unknown".to_owned()),
                    temperature.unwrap_or_else(|| "unknown".to_owned()),
                ))
                .or_default()
                .push(duration);
        }
        for (class, temperature, duration) in lock_wait_samples_in_file(&file) {
            samples
                .entry((
                    session.clone(),
                    project.clone(),
                    Stage::LockWait,
                    class.unwrap_or_else(|| "unknown".to_owned()),
                    temperature.unwrap_or_else(|| "unknown".to_owned()),
                ))
                .or_default()
                .push(duration);
        }
    }
    samples
        .into_iter()
        .map(
            |((session, project, stage, class, temperature), mut samples)| {
                samples.sort_by(f64::total_cmp);
                StagePercentiles {
                    stage,
                    session,
                    project,
                    class,
                    temperature,
                    count: samples.len(),
                    p50_ms: nearest_rank(&samples, 50.0),
                    p95_ms: nearest_rank(&samples, 95.0),
                    p99_ms: nearest_rank(&samples, 99.0),
                    max_ms: samples.last().copied(),
                }
            },
        )
        .collect()
}

/// One terminal class a request reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OutcomeClass {
    /// A successful, complete answer.
    Complete,
    /// A successful answer the protocol marks as partial (`isIncomplete`).
    Partial,
    /// The client's `$/cancelRequest` was answered (`RequestCanceled`).
    Cancelled,
    /// The server cancelled the work (`ServerCancelled`).
    ServerCancelled,
    /// The answer was refused as stale (`ContentModified`).
    Stale,
    /// Any other JSON-RPC error.
    Error,
    /// No terminal response was observed for a request the trace received.
    Unanswered,
}

impl OutcomeClass {
    /// The stable spelling.
    pub fn name(self) -> &'static str {
        match self {
            OutcomeClass::Complete => "complete",
            OutcomeClass::Partial => "partial",
            OutcomeClass::Cancelled => "cancelled",
            OutcomeClass::ServerCancelled => "server_cancelled",
            OutcomeClass::Stale => "stale",
            OutcomeClass::Error => "error",
            OutcomeClass::Unanswered => "unanswered",
        }
    }

    /// Whether this class may be counted as a successful latency sample.
    ///
    /// Only `complete` and `partial` are successes. Cancellation, stale and
    /// every error are deliberately excluded: counting them would turn a fast
    /// refusal into a low-latency success.
    pub fn is_success(self) -> bool {
        matches!(self, OutcomeClass::Complete | OutcomeClass::Partial)
    }
}

/// One (`session`, label, class, temperature) cell's terminal counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeRow {
    pub session: String,
    pub project: Option<String>,
    /// The capability name when the harness index supplied one, otherwise the
    /// method, otherwise `unattributed`.
    pub label: String,
    pub class: String,
    pub temperature: String,
    pub complete: usize,
    pub partial: usize,
    pub cancelled: usize,
    pub server_cancelled: usize,
    pub stale: usize,
    pub errors: usize,
    pub unanswered: usize,
}

impl OutcomeRow {
    /// Every terminal accounted for.
    pub fn total(&self) -> usize {
        self.complete
            + self.partial
            + self.cancelled
            + self.server_cancelled
            + self.stale
            + self.errors
            + self.unanswered
    }

    /// Requests that may enter a success latency sample.
    pub fn successes(&self) -> usize {
        self.complete + self.partial
    }
}

/// Terminal-class report per trace session, capability and class.
///
/// This is the three-way statistic the issue asks for: complete, partial (a
/// legal protocol partial answer), and the error/cancellation classes, kept
/// apart so a cancel storm cannot look like a fast successful workload. The
/// answer's own `isIncomplete` flag is the partial fact; every JSON-RPC error
/// code is mapped explicitly and an id with no response is `unanswered`, never
/// complete.
///
/// `index` optionally supplies the capability a request id was sent for (the
/// SLO harness records it); without one the row is labelled by method.
pub fn outcome_report(root: &Path, index: Option<&RequestIndex>) -> Vec<OutcomeRow> {
    type Key = (String, String, String, String);
    let mut rows: BTreeMap<Key, OutcomeRow> = BTreeMap::new();
    for file in trace_files(root) {
        let (session, project, brackets) = parse_trace_file(&file);
        for (id, bracket) in brackets {
            let label = index
                .and_then(|index| index.capability_of(&id))
                .map(|capability| capability.name().to_owned())
                .or_else(|| bracket.method.clone())
                .unwrap_or_else(|| "unattributed".to_owned());
            let class = bracket
                .class
                .clone()
                .unwrap_or_else(|| "unknown".to_owned());
            let temperature = bracket
                .temperature
                .clone()
                .unwrap_or_else(|| "unknown".to_owned());
            let class_name = classify(&bracket);
            let row = rows
                .entry((
                    session.clone(),
                    label.clone(),
                    class.clone(),
                    temperature.clone(),
                ))
                .or_insert_with(|| OutcomeRow {
                    session: session.clone(),
                    project: project.clone(),
                    label,
                    class,
                    temperature,
                    complete: 0,
                    partial: 0,
                    cancelled: 0,
                    server_cancelled: 0,
                    stale: 0,
                    errors: 0,
                    unanswered: 0,
                });
            match class_name {
                OutcomeClass::Complete => row.complete += 1,
                OutcomeClass::Partial => row.partial += 1,
                OutcomeClass::Cancelled => row.cancelled += 1,
                OutcomeClass::ServerCancelled => row.server_cancelled += 1,
                OutcomeClass::Stale => row.stale += 1,
                OutcomeClass::Error => row.errors += 1,
                OutcomeClass::Unanswered => row.unanswered += 1,
            }
        }
    }
    rows.into_values().collect()
}

/// Classify one bracket's terminal fact.
fn classify(bracket: &Bracket) -> OutcomeClass {
    if !bracket.answered {
        return OutcomeClass::Unanswered;
    }
    match bracket.error_code {
        // LSP's reserved codes: the client asked, the server refused the work,
        // or the answer was refused because an input moved.
        Some(-32800) => OutcomeClass::Cancelled,
        Some(-32802) => OutcomeClass::ServerCancelled,
        Some(-32801) => OutcomeClass::Stale,
        Some(_) => OutcomeClass::Error,
        None if bracket.partial => OutcomeClass::Partial,
        None => OutcomeClass::Complete,
    }
}

/// Request-attributed lock waits in one file.
///
/// The wait is nested inside compute, so its duration travels on the record
/// (`elapsed_us`) instead of being inferred from the file's ordering.
fn lock_wait_samples_in_file(file: &Path) -> Vec<(Option<String>, Option<String>, f64)> {
    let mut samples = Vec::new();
    let Ok(text) = std::fs::read_to_string(file) else {
        return samples;
    };
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("event").and_then(Value::as_str) != Some("stage")
            || record.get("stage").and_then(Value::as_str) != Some("lock_wait")
        {
            continue;
        }
        let Some(micros) = record.get("elapsed_us").and_then(Value::as_u64) else {
            continue;
        };
        samples.push((
            record
                .get("class")
                .and_then(Value::as_str)
                .map(str::to_owned),
            record
                .get("temperature")
                .and_then(Value::as_str)
                .map(str::to_owned),
            micros as f64 / 1000.0,
        ));
    }
    samples
}

/// Session-scoped `_start`/`_end` stage pairs in one file: publication and
/// index observation, which belong to no single request id.
///
/// A duplicate start before its end is ambiguous (the trace is single-threaded
/// for both stages), so it invalidates the open pair instead of silently
/// pairing the end with whichever start happened to arrive last. An unmatched
/// start produces no span.
fn session_stage_spans_in_file(file: &Path) -> Vec<(Stage, Option<String>, Option<String>, f64)> {
    let mut spans = Vec::new();
    let Ok(text) = std::fs::read_to_string(file) else {
        return spans;
    };
    let mut starts: std::collections::BTreeMap<Stage, (f64, Option<String>, Option<String>)> =
        std::collections::BTreeMap::new();
    // A stage whose start was duplicated before its end: neither pair is
    // trustworthy, so the next end is consumed without producing a span.
    let mut poisoned = std::collections::BTreeSet::<Stage>::new();
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("event").and_then(Value::as_str) != Some("stage") {
            continue;
        }
        let Some(stage) = record.get("stage").and_then(Value::as_str) else {
            continue;
        };
        let (stage, end) = match stage {
            "publish_start" => (Stage::Publish, false),
            "publish_end" => (Stage::Publish, true),
            "index_observe_start" => (Stage::IndexObservation, false),
            "index_observe_end" => (Stage::IndexObservation, true),
            "reclaim_start" => (Stage::Reclaim, false),
            "reclaim_end" => (Stage::Reclaim, true),
            "host_retire_start" => (Stage::HostRetire, false),
            "host_retire_end" => (Stage::HostRetire, true),
            _ => continue,
        };
        let Some(elapsed) = record.get("elapsed_ms").and_then(Value::as_f64) else {
            continue;
        };
        let class = record
            .get("class")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let temperature = record
            .get("temperature")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if end {
            if poisoned.remove(&stage) {
                starts.remove(&stage);
                continue;
            }
            if let Some((start, class, temperature)) = starts.remove(&stage)
                && elapsed >= start
            {
                spans.push((stage, class, temperature, elapsed - start));
            }
        } else if starts.remove(&stage).is_some() || poisoned.contains(&stage) {
            // A second start before any end: drop the open pair rather than
            // letting the later start overwrite it and fabricate a shorter span.
            poisoned.insert(stage);
        } else {
            starts.insert(stage, (elapsed, class, temperature));
        }
    }
    spans
}

/// Every `.jsonl` file below `root`, one directory level deep.
fn trace_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(inner) = std::fs::read_dir(&path) {
                for inner in inner.flatten() {
                    let child = inner.path();
                    if child
                        .extension()
                        .is_some_and(|extension| extension == "jsonl")
                    {
                        files.push(child);
                    }
                }
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            files.push(path);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_request_bracket_yields_both_server_clocks() {
        let lines = [
            r#"{"event":"message","direction":"client_to_server","elapsed_ms":100.0,"message":{"id":7,"method":"textDocument/hover"}}"#,
            r#"{"event":"stage","stage":"start","request":7,"elapsed_ms":110.5}"#,
            r#"{"event":"stage","stage":"compute_end","request":7,"elapsed_ms":118.5}"#,
            r#"{"event":"send","direction":"server_to_client","elapsed_ms":121.0,"message":{"id":7}}"#,
        ];
        let mut bracket = Bracket::default();
        for line in lines {
            let (id, part) = parse_line(line).expect("a bracketed record");
            assert_eq!(id, "7");
            if part.method.is_some() {
                bracket.method = part.method.clone();
            }
            if part.receive.is_some() {
                bracket.receive = part.receive;
            }
            if part.start.is_some() {
                bracket.start = part.start;
            }
            if part.compute_end.is_some() {
                bracket.compute_end = part.compute_end;
            }
            if part.write.is_some() {
                bracket.write = part.write;
            }
        }
        assert_eq!(bracket.receive_to_write_ms(), Some(21.0));
        assert_eq!(bracket.compute_ms(), Some(8.0));
        assert_eq!(bracket.method.as_deref(), Some("textDocument/hover"));
    }

    #[test]
    fn a_missing_or_out_of_order_bracket_is_none_not_zero() {
        let bracket = Bracket {
            receive: Some(10.0),
            write: None,
            ..Bracket::default()
        };
        assert_eq!(bracket.receive_to_write_ms(), None);
        let backwards = Bracket {
            start: Some(20.0),
            compute_end: Some(10.0),
            ..Bracket::default()
        };
        assert_eq!(backwards.compute_ms(), None);
    }

    #[test]
    fn a_non_request_record_is_ignored() {
        assert!(parse_line(r#"{"event":"log","elapsed_ms":1.0}"#).is_none());
        assert!(parse_line(
            r#"{"event":"message","direction":"client_to_server","message":{"id":1,"method":"x"}}"#
        )
        .is_none());
        assert!(parse_line("not json").is_none());
        assert!(
            parse_line(
                r#"{"event":"message","direction":"client_to_server","elapsed_ms":1.0,"message":{"method":"x"}}"#
            )
            .is_none(),
            "a notification has no request id"
        );
    }

    #[test]
    fn a_directory_of_trace_files_is_parsed_by_extension() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let nested = directory.path().join("session");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::write(
            nested.join("run.jsonl"),
            concat!(
                "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":1.0,",
                "\"message\":{\"id\":\"req-1\",\"method\":\"textDocument/definition\"}}\n",
                "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":4.0,",
                "\"message\":{\"id\":\"req-1\"}}\n",
            ),
        )
        .expect("write");
        let brackets = parse_trace(directory.path());
        assert_eq!(
            brackets.get("req-1").and_then(Bracket::receive_to_write_ms),
            Some(3.0)
        );
    }

    /// Two requests of the **same method** are attributed to the two different
    /// capabilities the harness sent them for. This is the whole reason the
    /// index exists: the method alone cannot tell scope completion from member
    /// completion.
    #[test]
    fn two_requests_of_one_method_join_to_their_own_capabilities() {
        let lines = [
            r#"{"event":"message","direction":"client_to_server","elapsed_ms":10.0,"message":{"id":11,"method":"textDocument/completion"}}"#,
            r#"{"event":"send","direction":"server_to_client","elapsed_ms":12.0,"message":{"id":11}}"#,
            r#"{"event":"message","direction":"client_to_server","elapsed_ms":20.0,"message":{"id":12,"method":"textDocument/completion"}}"#,
            r#"{"event":"send","direction":"server_to_client","elapsed_ms":27.0,"message":{"id":12}}"#,
            r#"{"event":"message","direction":"client_to_server","elapsed_ms":30.0,"message":{"id":"hover-1","method":"textDocument/hover"}}"#,
            r#"{"event":"send","direction":"server_to_client","elapsed_ms":33.5,"message":{"id":"hover-1"}}"#,
        ];
        let mut brackets: BTreeMap<String, Bracket> = BTreeMap::new();
        for line in lines {
            let (id, part) = parse_line(line).expect("a bracketed record");
            let entry = brackets.entry(id).or_default();
            if part.method.is_some() {
                entry.method = part.method;
            }
            for (slot, value) in [
                (&mut entry.receive, part.receive),
                (&mut entry.start, part.start),
                (&mut entry.compute_end, part.compute_end),
                (&mut entry.write, part.write),
            ] {
                if value.is_some() {
                    *slot = value;
                }
            }
        }
        let mut index = RequestIndex::new();
        assert!(index.record("11", Capability::CompletionScope));
        assert!(index.record("12", Capability::CompletionMember));
        assert!(index.record("hover-1", Capability::Hover));
        let joined = join(&index, &brackets);
        assert!(joined.is_complete(), "{:?}", joined.unattributed);
        let scope = joined.brackets(Capability::CompletionScope);
        let member = joined.brackets(Capability::CompletionMember);
        let hover = joined.brackets(Capability::Hover);
        assert_eq!(scope.len(), 1);
        assert_eq!(member.len(), 1);
        assert_eq!(hover.len(), 1);
        assert_eq!(scope[0].0, "11");
        assert_eq!(member[0].0, "12");
        assert_eq!(
            scope[0].1.receive_to_write_ms(),
            Some(2.0),
            "each request keeps its own bracket"
        );
        assert_eq!(member[0].1.receive_to_write_ms(), Some(7.0));
        assert_eq!(
            hover[0].1.receive_to_write_ms(),
            Some(3.5),
            "a string id joins exactly like a numeric one"
        );
        // The method is carried, but it was never the attribution input.
        assert_eq!(
            member[0].1.method.as_deref(),
            Some("textDocument/completion")
        );
    }

    /// An id the harness never recorded is explicitly unknown — the same method
    /// as two attributed requests does not make it guessable.
    #[test]
    fn an_unrecorded_request_is_unknown_not_guessed_from_its_method() {
        let mut brackets = BTreeMap::new();
        brackets.insert(
            "99".to_owned(),
            Bracket {
                method: Some("textDocument/completion".to_owned()),
                receive: Some(1.0),
                write: Some(2.0),
                ..Bracket::default()
            },
        );
        let mut index = RequestIndex::new();
        index.record("11", Capability::CompletionScope);
        let joined = join(&index, &brackets);
        assert!(joined.by_capability.is_empty(), "nothing was attributed");
        assert_eq!(joined.unattributed.len(), 1);
        let unattributed = &joined.unattributed[0];
        assert_eq!(unattributed.id, "99");
        assert_eq!(
            unattributed.method.as_deref(),
            Some("textDocument/completion")
        );
        assert_eq!(unattributed.reason, UnattributedReason::NotRecorded);
        assert!(unattributed.reason.message().contains("unknown"));
        assert!(!joined.is_complete());
    }

    /// A conflicting record attributes the id to neither capability, and says
    /// so instead of picking whichever came last.
    #[test]
    fn a_conflicting_record_is_reported_rather_than_resolved() {
        let mut index = RequestIndex::new();
        assert!(index.record("7", Capability::Hover));
        assert!(!index.record("7", Capability::References));
        assert_eq!(index.len(), 1);
        let mut brackets = BTreeMap::new();
        brackets.insert(
            "7".to_owned(),
            Bracket {
                method: Some("textDocument/hover".to_owned()),
                receive: Some(1.0),
                write: Some(2.0),
                ..Bracket::default()
            },
        );
        let joined = join(&index, &brackets);
        assert!(joined.by_capability.is_empty());
        assert_eq!(joined.unattributed.len(), 1);
        assert_eq!(
            joined.unattributed[0].reason,
            UnattributedReason::Conflicting {
                first: Capability::Hover,
                second: Capability::References,
            }
        );
    }

    /// A recorded id the trace does not contain is listed as missing, so a
    /// report cannot claim a bracket it never saw.
    #[test]
    fn a_recorded_id_without_a_bracket_is_listed_as_missing() {
        let mut index = RequestIndex::new();
        index.record("1", Capability::Hover);
        index.record("2", Capability::Hover);
        let mut brackets = BTreeMap::new();
        brackets.insert("1".to_owned(), Bracket::default());
        let joined = join(&index, &brackets);
        assert_eq!(joined.missing, vec!["2".to_owned()]);
        assert_eq!(joined.attributed_count(), 1);
        assert!(!joined.is_complete());
    }

    fn trace_dir(lines: &[&str]) -> tempfile::TempDir {
        let directory = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(directory.path().join("run.jsonl"), lines.join("\n")).expect("write");
        directory
    }

    fn trace_dir_files(files: &[(&str, &str)]) -> tempfile::TempDir {
        let directory = tempfile::TempDir::new().expect("tempdir");
        for (name, contents) in files {
            std::fs::write(directory.path().join(name), contents).expect("write");
        }
        directory
    }

    fn receive_line(id: i32, elapsed: f64, session: &str) -> String {
        format!(
            "{{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":{elapsed},\"session\":\"{session}\",\"message\":{{\"id\":{id},\"method\":\"textDocument/completion\"}}}}"
        )
    }

    fn prepare_line(
        id: i32,
        elapsed: f64,
        class: &str,
        temperature: &str,
        session: &str,
    ) -> String {
        format!(
            "{{\"event\":\"stage\",\"stage\":\"prepare\",\"request\":{id},\"method\":\"textDocument/completion\",\"revision\":3,\"queue_depth\":1,\"class\":\"{class}\",\"temperature\":\"{temperature}\",\"session\":\"{session}\",\"elapsed_ms\":{elapsed}}}"
        )
    }

    /// Two sessions in the same trace root reuse request id 1. The report must
    /// keep both cells instead of letting the second file overwrite the first
    #[test]
    fn two_sessions_with_the_same_request_id_keep_two_cells() {
        let directory = trace_dir_files(&[
            (
                "a.jsonl",
                &[
                    receive_line(1, 0.0, "session-a"),
                    prepare_line(1, 2.0, "interactive", "hot", "session-a"),
                ]
                .join("\n"),
            ),
            (
                "b.jsonl",
                &[
                    receive_line(1, 0.0, "session-b"),
                    prepare_line(1, 5.0, "background", "cold", "session-b"),
                ]
                .join("\n"),
            ),
        ]);
        let report = stage_report(directory.path());
        let prepares: Vec<&StagePercentiles> = report
            .iter()
            .filter(|row| row.stage == Stage::Prepare)
            .collect();
        assert_eq!(
            prepares.len(),
            2,
            "one Prepare cell per session, not one merged cell: {report:#?}"
        );
        let interactive = prepares
            .iter()
            .find(|row| row.class == "interactive")
            .expect("the interactive session's cell");
        assert_eq!(interactive.session, "session-a");
        assert_eq!(interactive.temperature, "hot");
        assert_eq!(interactive.p50_ms, Some(2.0));
        let background = prepares
            .iter()
            .find(|row| row.class == "background")
            .expect("the background session's cell");
        assert_eq!(background.session, "session-b");
        assert_eq!(background.temperature, "cold");
        assert_eq!(background.p50_ms, Some(5.0));
    }

    /// Multi-sample cells use the report's own sort and nearest-rank arithmetic:
    /// odd and even counts, P50/P95/P99 and max.
    #[test]
    fn a_multi_sample_cell_reports_nearest_rank_percentiles() {
        let mut lines = Vec::new();
        for (offset, id) in (1..=5).enumerate() {
            let sample = (offset + 1) as f64;
            lines.push(receive_line(id, sample, "session-a"));
            lines.push(prepare_line(
                id,
                sample * 2.0,
                "interactive",
                "hot",
                "session-a",
            ));
        }
        for (offset, id) in (6..=9).enumerate() {
            let sample = (offset + 10) as f64;
            lines.push(receive_line(id, sample, "session-a"));
            lines.push(prepare_line(
                id,
                sample * 2.0,
                "background",
                "cold",
                "session-a",
            ));
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = stage_report(directory.path());
        let row = |class: &str| {
            report
                .iter()
                .find(|row| row.stage == Stage::Prepare && row.class == class)
                .unwrap_or_else(|| panic!("a Prepare row for {class}: {report:#?}"))
        };
        // Five samples 1..5: sorted, P50 rank 3, P95 rank 5, P99 rank 5.
        let odd = row("interactive");
        assert_eq!(odd.count, 5);
        assert_eq!(
            (odd.p50_ms, odd.p95_ms, odd.p99_ms, odd.max_ms),
            (Some(3.0), Some(5.0), Some(5.0), Some(5.0))
        );
        // Four samples 10..13: P50 rank 2, P95 rank 4, P99 rank 4.
        let even = row("background");
        assert_eq!(even.count, 4);
        assert_eq!(
            (even.p50_ms, even.p95_ms, even.p99_ms, even.max_ms),
            (Some(11.0), Some(13.0), Some(13.0), Some(13.0))
        );
    }

    /// A duplicated or unmatched session-stage start produces no fabricated
    /// span.
    #[test]
    fn a_duplicated_or_unclosed_session_stage_produces_no_span() {
        let lines = [
            "{\"event\":\"stage\",\"stage\":\"publish_start\",\"request\":null,\"elapsed_ms\":1.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"publish_start\",\"request\":null,\"elapsed_ms\":2.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"publish_end\",\"request\":null,\"elapsed_ms\":3.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"index_observe_start\",\"request\":null,\"elapsed_ms\":4.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"index_observe_start\",\"request\":null,\"elapsed_ms\":5.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"index_observe_end\",\"request\":null,\"elapsed_ms\":7.0,\"class\":\"background\",\"temperature\":\"cold\",\"session\":\"s\"}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = stage_report(directory.path());
        assert!(
            report
                .iter()
                .all(|row| row.stage != Stage::Publish && row.stage != Stage::IndexObservation),
            "a duplicate start and an unmatched start fabricate no span: {report:#?}"
        );
    }

    fn stage_line(stage: &str, id: i32, elapsed: f64, class: &str, temperature: &str) -> String {
        format!(
            "{{\"event\":\"stage\",\"stage\":\"{stage}\",\"request\":{id},\"method\":\"textDocument/completion\",\"revision\":3,\"queue_depth\":1,\"class\":\"{class}\",\"temperature\":\"{temperature}\",\"elapsed_ms\":{elapsed}}}"
        )
    }

    /// The staged report is grouped by class and temperature and its
    /// percentiles are the same nearest-rank function the SLO report uses.
    #[test]
    fn the_staged_report_groups_by_class_and_temperature() {
        let lines = [
            "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":0.0,\"message\":{\"id\":1,\"method\":\"textDocument/completion\"}}".to_owned(),
            stage_line("prepare", 1, 2.0, "interactive", "hot"),
            stage_line("enqueued", 1, 3.0, "interactive", "hot"),
            stage_line("start", 1, 5.0, "interactive", "hot"),
            stage_line("compute_end", 1, 9.0, "interactive", "hot"),
            stage_line("serialize_start", 1, 10.0, "interactive", "hot"),
            stage_line("serialize_end", 1, 12.0, "interactive", "hot"),
            "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":15.0,\"message\":{\"id\":1}}".to_owned(),
            "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":20.0,\"message\":{\"id\":2,\"method\":\"textDocument/diagnostic\"}}".to_owned(),
            stage_line("prepare", 2, 24.0, "background", "cold"),
            stage_line("enqueued", 2, 25.0, "background", "cold"),
            stage_line("start", 2, 26.0, "background", "cold"),
            stage_line("compute_end", 2, 36.0, "background", "cold"),
            stage_line("serialize_start", 2, 37.0, "background", "cold"),
            stage_line("serialize_end", 2, 40.0, "background", "cold"),
            "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":44.0,\"message\":{\"id\":2}}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = stage_report(directory.path());
        let row = |stage: Stage, class: &str, temperature: &str| {
            report
                .iter()
                .find(|row| {
                    row.stage == stage && row.class == class && row.temperature == temperature
                })
                .unwrap_or_else(|| panic!("a {stage:?} row for {class}/{temperature}: {report:#?}"))
        };
        let prepare = row(Stage::Prepare, "interactive", "hot");
        assert_eq!(prepare.count, 1);
        assert_eq!(
            (prepare.p50_ms, prepare.p95_ms, prepare.max_ms),
            (Some(2.0), Some(2.0), Some(2.0))
        );
        let queue_wait = row(Stage::QueueWait, "interactive", "hot");
        assert_eq!(queue_wait.p50_ms, Some(2.0), "enqueued 3 → start 5");
        let compute = row(Stage::Compute, "background", "cold");
        assert_eq!(compute.p50_ms, Some(10.0), "start 26 → compute_end 36");
        let serialize = row(Stage::Serialize, "background", "cold");
        assert_eq!(serialize.p50_ms, Some(3.0), "serialize 37 → 40");
        let write = row(Stage::Write, "background", "cold");
        assert_eq!(write.p50_ms, Some(4.0), "serialize_end 40 → send 44");
        assert_eq!(
            report.len(),
            12,
            "six request stages × two cells, no cross-cell mixing: {report:#?}"
        );
    }

    /// The three-way outcome report separates complete, partial and every
    /// non-success class; cancellation and errors never count as successes
    #[test]
    fn the_outcome_report_keeps_complete_partial_and_errors_apart() {
        let mut lines = Vec::new();
        for id in 1..=7 {
            lines.push(format!(
                "{{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":{}.0,\"session\":\"s\",\"message\":{{\"id\":{id},\"method\":\"textDocument/completion\"}}}}",
                id as f64
            ));
        }
        let responses = [
            (1, "{\"items\":[]}"),
            (2, "{\"isIncomplete\":true,\"items\":[]}"),
            (3, "{\"code\":-32800,\"message\":\"request cancelled\"}"),
            (4, "{\"code\":-32802,\"message\":\"server cancelled\"}"),
            (5, "{\"code\":-32801,\"message\":\"content modified\"}"),
            (6, "{\"code\":-32603,\"message\":\"internal error\"}"),
        ];
        for (id, body) in responses {
            let field = if id <= 2 {
                format!("\"result\":{body}")
            } else {
                format!("\"error\":{body}")
            };
            lines.push(format!(
                "{{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":{},\"session\":\"s\",\"message\":{{\"id\":{id},{field}}}}}",
                id as f64 + 0.5
            ));
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = outcome_report(directory.path(), None);
        assert_eq!(report.len(), 1, "one cell: {report:#?}");
        let row = &report[0];
        assert_eq!(row.complete, 1);
        assert_eq!(row.partial, 1);
        assert_eq!(row.cancelled, 1);
        assert_eq!(row.server_cancelled, 1);
        assert_eq!(row.stale, 1);
        assert_eq!(row.errors, 1);
        assert_eq!(row.unanswered, 1);
        assert_eq!(row.total(), 7);
        assert_eq!(row.successes(), 2, "only complete + partial are successes");
        assert!(!OutcomeClass::Cancelled.is_success());
        assert!(!OutcomeClass::ServerCancelled.is_success());
        assert!(!OutcomeClass::Stale.is_success());
        assert!(!OutcomeClass::Error.is_success());
        assert!(!OutcomeClass::Unanswered.is_success());
        assert!(OutcomeClass::Partial.is_success());
    }

    /// A server→client **request** is not a terminal answer: it must stay
    /// `unanswered` rather than being counted complete from its id alone.
    #[test]
    fn a_server_to_client_request_is_not_counted_as_answered() {
        let lines = [
            "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":0.0,\"session\":\"s\",\"message\":{\"id\":1,\"method\":\"workspace/symbol\"}}".to_owned(),
            "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":1.0,\"session\":\"s\",\"message\":{\"id\":99,\"method\":\"workspace/configuration\",\"params\":{}}}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = outcome_report(directory.path(), None);
        let row = report
            .iter()
            .find(|row| row.label == "workspace/symbol")
            .expect("the client request's row");
        assert_eq!(row.unanswered, 1);
        assert_eq!(row.complete, 0);
        assert_eq!(row.total(), 1);
    }

    /// A harness capability index labels the cell by capability, not method.
    #[test]
    fn the_outcome_report_uses_the_recorded_capability_when_present() {
        let lines = [
            "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":0.0,\"session\":\"s\",\"message\":{\"id\":1,\"method\":\"textDocument/completion\"}}".to_owned(),
            "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":1.0,\"session\":\"s\",\"message\":{\"id\":1,\"result\":{\"items\":[]}}}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let mut index = RequestIndex::new();
        index.record("1", Capability::CompletionScope);
        let report = outcome_report(directory.path(), Some(&index));
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].label, "completion_scope");
        assert_eq!(report[0].complete, 1);
    }

    /// Lock waits are their own stage, carry their measured duration and are
    /// grouped by the requesting class/temperature.
    #[test]
    fn a_lock_wait_is_its_own_stage_with_its_measured_duration() {
        let lines = [
            "{\"event\":\"stage\",\"stage\":\"lock_wait\",\"request\":7,\"method\":\"textDocument/completion\",\"revision\":3,\"queue_depth\":1,\"class\":\"interactive\",\"temperature\":\"hot\",\"elapsed_us\":1500,\"session\":\"s\"}".to_owned(),
            "{\"event\":\"stage\",\"stage\":\"lock_wait\",\"request\":8,\"method\":\"textDocument/completion\",\"revision\":3,\"queue_depth\":1,\"class\":\"interactive\",\"temperature\":\"hot\",\"elapsed_us\":500,\"session\":\"s\"}".to_owned(),
            // No duration: not a sample, not a zero.
            "{\"event\":\"stage\",\"stage\":\"lock_wait\",\"request\":9,\"method\":\"textDocument/completion\",\"revision\":3,\"queue_depth\":1,\"class\":\"interactive\",\"temperature\":\"hot\",\"session\":\"s\"}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = stage_report(directory.path());
        let lock = report
            .iter()
            .find(|row| row.stage == Stage::LockWait)
            .unwrap_or_else(|| panic!("a lock-wait row: {report:#?}"));
        assert_eq!(lock.count, 2, "only the measured waits are samples");
        assert_eq!(lock.p50_ms, Some(0.5), "nearest rank over two samples");
        assert_eq!(lock.max_ms, Some(1.5));
        assert_eq!(lock.class, "interactive");
        assert_eq!(lock.temperature, "hot");
    }

    /// A build whose trace lacks the response observers reports no serialize
    /// row instead of a zero.
    #[test]
    fn a_stage_without_observers_is_absent_not_zero() {
        let lines = [
            "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":0.0,\"message\":{\"id\":9,\"method\":\"textDocument/hover\"}}".to_owned(),
            stage_line("prepare", 9, 1.0, "interactive", "hot"),
            stage_line("enqueued", 9, 1.5, "interactive", "hot"),
            stage_line("start", 9, 2.0, "interactive", "hot"),
            stage_line("compute_end", 9, 3.0, "interactive", "hot"),
            "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":4.0,\"message\":{\"id\":9}}".to_owned(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let directory = trace_dir(&refs);
        let report = stage_report(directory.path());
        assert!(
            report
                .iter()
                .all(|row| row.stage != Stage::Serialize && row.stage != Stage::Write),
            "an unobserved stage has no row: {report:#?}"
        );
        assert!(report.iter().any(|row| row.stage == Stage::Compute));
    }

    /// Publication and index observation are session stages: they pair their
    /// own start/end records and keep the background/cold dimensions.
    #[test]
    fn publication_and_index_observation_are_session_stages() {
        let lines = [
            "{\"event\":\"stage\",\"stage\":\"publish_start\",\"request\":null,\"method\":\"projectPublication\",\"revision\":4,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":10.0}",
            "{\"event\":\"stage\",\"stage\":\"publish_end\",\"request\":null,\"method\":\"projectPublication\",\"revision\":4,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":13.0}",
            "{\"event\":\"stage\",\"stage\":\"index_observe_start\",\"request\":null,\"method\":\"arkts/indexObservation\",\"revision\":4,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":20.0}",
            "{\"event\":\"stage\",\"stage\":\"index_observe_end\",\"request\":null,\"method\":\"arkts/indexObservation\",\"revision\":4,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":27.0}",
            "{\"event\":\"stage\",\"stage\":\"reclaim_start\",\"request\":null,\"method\":\"arkts/indexReclaim\",\"revision\":0,\"queue_depth\":2,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":30.0}",
            "{\"event\":\"stage\",\"stage\":\"reclaim_end\",\"request\":null,\"method\":\"arkts/indexReclaim\",\"revision\":0,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":34.0}",
            "{\"event\":\"stage\",\"stage\":\"host_retire_start\",\"request\":null,\"method\":\"analysis/retirement\",\"revision\":0,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":40.0}",
            "{\"event\":\"stage\",\"stage\":\"host_retire_end\",\"request\":null,\"method\":\"analysis/retirement\",\"revision\":0,\"queue_depth\":0,\"class\":\"background\",\"temperature\":\"cold\",\"elapsed_ms\":42.0}",
        ];
        let directory = trace_dir(&lines);
        let report = stage_report(directory.path());
        let find = |stage: Stage| {
            report
                .iter()
                .find(|row| row.stage == stage)
                .unwrap_or_else(|| panic!("a {stage:?} row: {report:#?}"))
        };
        assert_eq!(find(Stage::Publish).p50_ms, Some(3.0));
        assert_eq!(find(Stage::Publish).class, "background");
        assert_eq!(find(Stage::Publish).temperature, "cold");
        assert_eq!(find(Stage::IndexObservation).p50_ms, Some(7.0));
        assert_eq!(find(Stage::Reclaim).p50_ms, Some(4.0));
        assert_eq!(find(Stage::HostRetire).p50_ms, Some(2.0));
    }

    /// The file-level entry point joins a directory the same way.
    #[test]
    fn a_trace_directory_joins_by_request_id() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(
            directory.path().join("run.jsonl"),
            concat!(
                "{\"event\":\"message\",\"direction\":\"client_to_server\",\"elapsed_ms\":1.0,",
                "\"message\":{\"id\":5,\"method\":\"textDocument/completion\"}}\n",
                "{\"event\":\"send\",\"direction\":\"server_to_client\",\"elapsed_ms\":6.0,",
                "\"message\":{\"id\":5}}\n",
            ),
        )
        .expect("write");
        let mut index = RequestIndex::new();
        index.record("5", Capability::CompletionResource);
        let joined = join_trace(directory.path(), &index);
        assert_eq!(
            joined
                .brackets(Capability::CompletionResource)
                .first()
                .and_then(|(_, bracket)| bracket.receive_to_write_ms()),
            Some(5.0)
        );
        assert!(joined.is_complete());
    }
}
