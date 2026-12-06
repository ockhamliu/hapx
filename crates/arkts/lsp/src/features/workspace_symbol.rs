//! `workspace/symbol` and `workspaceSymbol/resolve`.
//!
//! # What is served
//!
//! `workspace/symbol` answers from the compact [`SymbolCatalog`] over the
//! project declaration index, bounded to [`DEFAULT_SYMBOL_LIMIT`] ranked
//! candidates. That limit is a **product bound** on the ranked list, not a
//! completeness claim: the catalog itself is complete only when the
//! whole-project enumeration and the declaration build both prove it. Because
//! the request has no `isIncomplete` field, an unproven catalog is **refused**
//! with an explicit reason and recovery action rather than answered with a
//! partial list, and a complete catalog that cannot project one of its entries
//! is refused too.
//!
//! # The empty query
//!
//! An empty query keeps the "every declaration" semantics: it matches the whole
//! catalog and answers the stable `(match class, scope, file, declaration)`
//! ranked prefix, unlike the reference IDE which answers an empty list. The
//! prefix is bounded by [`DEFAULT_SYMBOL_LIMIT`] and the cut is **visible**, not
//! silent: when the catalog matched more rows than the bound, every returned
//! symbol's versioned `data` envelope carries `bounded: {limit, matched}`, and
//! the server states the same counts in the request's work-done message and
//! trace. A non-empty query uses the same bound and the same marker.
//!
//! # Background preparation
//!
//! The catalog is not built on the request's critical path. After a project
//! publication the session prepares the generation on a background worker
//! ([`crate::analysis::CatalogPrewarmTicket`]); a request reads the prepared
//! generation, or waits for a preparation already in flight, or — after an edit
//! moved the revision — projects the delta from the previous generation's file
//! rows itself. A generation that was never prepared and has no previous
//! generation is an explicit refusal ([`workspace_symbol_answer_prepared`]),
//! never a cold whole-project build on a request worker and never a stale list.
//! The wait is bounded by [`SYMBOL_CATALOG_PREWARM_WAIT`], the documented cold
//! budget; past it the request refuses explicitly rather than blocking.
//!
//! # Lazy location
//!
//! A client that announces `workspace.symbol.resolveSupport` for
//! `location.range` receives the initial symbol with its URI only and a
//! versioned `data` envelope. [`resolve_workspace_symbol`] validates the
//! revision, declaration identity and name against the current catalog, then
//! fills the whole range. A symbol whose data is malformed, stale, or no longer
//! names a declaration is returned unchanged — never re-pointed at a different
//! declaration.
//!
//! The LSP 3.17 `WorkspaceSymbol` has no `detail` field; the field this layer
//! can fill on resolve is the standard `container_name`, so "resolve detail" is
//! the container qualifier plus the range.

use std::path::Path;
use std::time::Duration;

use lsp_types::{
    Location, OneOf, SymbolKind as LspSymbolKind, Uri, WorkspaceLocation, WorkspaceSymbol,
};
use serde_json::{Value, json};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol_catalog::{
    CatalogEntry, CatalogFile, DEFAULT_SYMBOL_LIMIT, DeclarationIdentity, SymbolCatalog,
};
use crate::analysis::symbol_search::{
    CatalogAccess, CatalogBuildReport, CatalogCounters, CatalogSource, CatalogUnready,
    SymbolUtf16Range,
};

/// How long a request waits for the background preparation of its own revision
/// before it refuses explicitly.
///
/// This is the **cold budget**, recorded separately from the steady-state
/// answer budget: a first request may wait for the one whole-project catalog
/// build the session scheduled after publication, and the wait is bounded so a
/// client is never left blocked by a preparation that cannot finish. A request
/// whose generation is already prepared, or whose generation can be projected
/// from the previous one, never waits.
pub const SYMBOL_CATALOG_PREWARM_WAIT: Duration = Duration::from_secs(20);

/// How long `workspaceSymbol/resolve` waits for an in-flight preparation.
///
/// Resolve follows an initial answer, so the generation is normally installed
/// already; the bound only covers the race with a preparation the client's own
/// query started. Past it the input symbol is returned unchanged (the contract
/// for every unverifiable resolve), never re-pointed from a different
/// generation.
pub const SYMBOL_CATALOG_RESOLVE_WAIT: Duration = Duration::from_millis(250);

/// The version of the `data` envelope this module writes and accepts.
const DATA_VERSION: u64 = 1;

/// Why a `workspace/symbol` request was refused.
///
/// The message is the client-visible explanation and names the recovery
/// action; the protocol layer maps it to `RequestFailed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSymbolRefusal {
    pub message: String,
}

/// The `workspace/symbol` answer for `query`.
///
/// `symbols` is the ranked, bounded prefix. `matched` is how many catalog rows
/// the query matched before the bound, so [`truncated`](Self::truncated) says
/// whether the prefix is the whole answer or a cut that must be reported.
#[derive(Clone, Debug)]
pub struct WorkspaceSymbolAnswer {
    pub symbols: Vec<WorkspaceSymbol>,
    pub matched: usize,
    pub limit: usize,
}

impl WorkspaceSymbolAnswer {
    /// Whether the catalog matched more rows than the answer carries.
    pub fn truncated(&self) -> bool {
        self.symbols.len() < self.matched
    }
}

/// The `workspace/symbol` answer for `query`, projected from `catalog`.
///
/// `resolve_support` is the client's advertised
/// `workspace.symbol.resolveSupport` for `location.range`: when `true`, the
/// initial symbols carry only a URI plus `data` and the client calls
/// `workspaceSymbol/resolve`; when `false`, every symbol is returned with its
/// full range so a client that cannot resolve still gets a usable location.
pub fn workspace_symbols(
    snapshot: &AnalysisSnapshot,
    query: &str,
    resolve_support: bool,
) -> Result<Vec<WorkspaceSymbol>, WorkspaceSymbolRefusal> {
    let catalog = snapshot.symbol_catalog();
    workspace_symbols_from_catalog(snapshot, &catalog, query, resolve_support)
}

/// The bounded `workspace/symbol` answer, built from the catalog this request
/// may answer from.
///
/// A prepared generation that is already installed is read directly; a build
/// already in flight is joined; a moved generation is projected by the request
/// itself. Anything else is an explicit refusal, never a partial or stale list
/// and never a cold whole-project build on this worker. This is the entry the
/// protocol server uses.
pub fn workspace_symbol_answer_prepared(
    snapshot: &AnalysisSnapshot,
    query: &str,
    resolve_support: bool,
) -> Result<PreparedWorkspaceSymbols, WorkspaceSymbolRefusal> {
    workspace_symbol_answer_prepared_with(
        snapshot,
        query,
        resolve_support,
        SYMBOL_CATALOG_PREWARM_WAIT,
    )
}

/// A prepared `workspace/symbol` answer with the provenance of the generation it
/// read.
///
/// The protocol layer traces a cold request from this: which of the three
/// outcomes obtained the catalog, how long the request waited for it, and — when
/// the background preparation produced this generation — the preparation's own
/// file/entry/build-time report. The answer itself is exactly
/// [`WorkspaceSymbolAnswer`]; the provenance is measurement state.
#[derive(Clone, Debug)]
pub struct PreparedWorkspaceSymbols {
    pub(crate) files_reused: usize,
    pub(crate) files_built: usize,
    pub(crate) catalog_entries: usize,
    pub answer: WorkspaceSymbolAnswer,
    pub source: CatalogSource,
    pub waited: Duration,
    pub preparation: Option<CatalogBuildReport>,
    pub counters: CatalogCounters,
}

/// [`workspace_symbol_answer_prepared`] with an explicit wait budget, for tests
/// and measurement that cannot spend the production cold budget.
pub fn workspace_symbol_answer_prepared_with(
    snapshot: &AnalysisSnapshot,
    query: &str,
    resolve_support: bool,
    wait: Duration,
) -> Result<PreparedWorkspaceSymbols, WorkspaceSymbolRefusal> {
    match snapshot.symbol_catalog_for_request(wait) {
        CatalogAccess::Prepared {
            catalog,
            waited,
            source,
            preparation,
            counters,
        } => Ok(PreparedWorkspaceSymbols {
            files_reused: catalog.files_reused,
            files_built: catalog.files_built,
            catalog_entries: catalog.entries.len(),
            answer: workspace_symbol_answer_from_catalog(
                snapshot,
                &catalog,
                query,
                resolve_support,
            )?,
            source,
            waited,
            preparation,
            counters,
        }),
        CatalogAccess::Unready { waited, reason } => Err(unready_refusal(snapshot, reason, waited)),
    }
}

/// [`workspace_symbols`] over a caller-held catalog.
///
/// The explicit-catalog entry exists for the bounded-budget tests and for a
/// caller that already holds the generation: the completeness refusal is a
/// property of the catalog, not of the default limits.
pub fn workspace_symbols_from_catalog(
    snapshot: &AnalysisSnapshot,
    catalog: &SymbolCatalog,
    query: &str,
    resolve_support: bool,
) -> Result<Vec<WorkspaceSymbol>, WorkspaceSymbolRefusal> {
    workspace_symbol_answer_from_catalog(snapshot, catalog, query, resolve_support)
        .map(|answer| answer.symbols)
}

/// [`workspace_symbols_from_catalog`] with the bound's report.
pub fn workspace_symbol_answer_from_catalog(
    snapshot: &AnalysisSnapshot,
    catalog: &SymbolCatalog,
    query: &str,
    resolve_support: bool,
) -> Result<WorkspaceSymbolAnswer, WorkspaceSymbolRefusal> {
    if let Some(refusal) = refusal(snapshot, catalog) {
        return Err(refusal);
    }
    let (entries, matched) = catalog.search_bounded(query, DEFAULT_SYMBOL_LIMIT);
    // The cut is the only reason a row is left out; the marker below and the
    // server's work-done message name it so a client can tell a ranked prefix
    // from a complete list (the protocol has no isIncomplete flag).
    let bounded = (matched > entries.len()).then_some(Bounded {
        limit: DEFAULT_SYMBOL_LIMIT,
        matched,
    });
    let mut symbols = Vec::with_capacity(entries.len());
    for entry in entries {
        let file = catalog.file_of(entry);
        let data = encode_data(catalog.revision, entry, bounded);
        // A complete catalog promises every retained declaration can be
        // presented. The row group and the declaration identity name the same
        // file by construction; a catalog whose two halves disagree cannot
        // project a trustworthy location, so the answer is refused rather than
        // shortened.
        if entry.identity.file != file.path {
            return Err(projection_refusal(
                entry,
                file,
                "its file row does not match the declaration identity",
            ));
        }
        // A complete catalog promises every retained declaration can be
        // presented. If one entry's URI cannot be projected, the answer is
        // refused: skipping it would be a silent short list, exactly what the
        // missing `isIncomplete` flag forbids.
        let Some(uri) = file_uri(file) else {
            return Err(projection_refusal(
                entry,
                file,
                "its URI is not a valid file URI",
            ));
        };
        let location = if resolve_support {
            OneOf::Right(WorkspaceLocation { uri })
        } else {
            OneOf::Left(location(uri, entry))
        };
        symbols.push(WorkspaceSymbol {
            name: entry.name.clone(),
            kind: LspSymbolKind::from(entry.kind),
            tags: None,
            container_name: entry.container.clone(),
            location,
            data: Some(data),
        });
    }
    Ok(WorkspaceSymbolAnswer {
        symbols,
        matched,
        limit: DEFAULT_SYMBOL_LIMIT,
    })
}

/// The refusal for a request whose generation cannot be served without a build
/// the request does not own.
///
/// The message distinguishes "nothing was ever prepared" from "the preparation
/// is still running"; both are answered, never papered over with a short or
/// stale list.
fn unready_refusal(
    snapshot: &AnalysisSnapshot,
    reason: CatalogUnready,
    waited: Duration,
) -> WorkspaceSymbolRefusal {
    let state = match reason {
        CatalogUnready::NeverPrepared => {
            "no background preparation has been scheduled for this project generation"
        }
        CatalogUnready::StillBuilding => {
            "the background preparation of this project generation is still running"
        }
        CatalogUnready::Cancelled => "the request was cancelled while it waited",
    };
    let waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
    let project = snapshot
        .whole_project_refusal()
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    WorkspaceSymbolRefusal {
        message: format!(
            "refused a workspace symbol answer: {state}{project} after {waited_ms} ms; the cold \
             catalog build is the background preparation's job, not a request's. \
             `workspace/symbol` has no isIncomplete flag, so no partial or stale list is \
             returned; retry the request, or run the `arkts.reloadProject` command \
             (`workspace/executeCommand`) and retry."
        ),
    }
}

/// The projections a bounded answer carries in every symbol's `data` envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounded {
    limit: usize,
    matched: usize,
}

/// The refusal for a catalog entry that cannot be projected to the protocol.
fn projection_refusal(
    entry: &CatalogEntry,
    file: &CatalogFile,
    reason: &str,
) -> WorkspaceSymbolRefusal {
    WorkspaceSymbolRefusal {
        message: format!(
            "refused a workspace symbol answer: the complete catalog contains `{}` in {}, but \
             {reason}. `workspace/symbol` has no isIncomplete flag, so the answer is refused \
             rather than shortened; run the `arkts.reloadProject` command (`workspace/executeCommand`) and retry.",
            entry.name,
            file.path.display()
        ),
    }
}

/// Resolve one `workspaceSymbol/resolve` request.
///
/// The returned symbol is the input symbol with its canonical name/kind,
/// container and full location refreshed from the current catalog. When the
/// data envelope is missing, malformed, written by another revision, or names
/// a declaration that no longer exists at that range/name, the input is
/// returned unchanged.
pub fn resolve_workspace_symbol(
    snapshot: &AnalysisSnapshot,
    mut symbol: WorkspaceSymbol,
) -> WorkspaceSymbol {
    let Some(data) = symbol.data.clone() else {
        return symbol;
    };
    let Some(envelope) = Envelope::decode(&data) else {
        return symbol;
    };
    if envelope.revision != snapshot.revision {
        return symbol;
    }
    // Resolve is a read of the answering generation: it joins a
    // preparation already in flight but never starts a cold whole-project build
    // on this request. An unprepared generation leaves the input symbol
    // unchanged, exactly like every other "cannot verify" answer here.
    let CatalogAccess::Prepared { catalog, .. } =
        snapshot.symbol_catalog_for_request(SYMBOL_CATALOG_RESOLVE_WAIT)
    else {
        return symbol;
    };
    if !catalog.complete() {
        return symbol;
    }
    let identity = DeclarationIdentity {
        file: envelope.file,
        selection_start: envelope.selection_start,
        selection_end: envelope.selection_end,
        kind: envelope.kind,
    };
    let Some(entry) = catalog.find(&identity, &envelope.name) else {
        return symbol;
    };
    let file = catalog.file_of(entry);
    let Some(uri) = file_uri(file) else {
        return symbol;
    };
    symbol.name = entry.name.clone();
    symbol.kind = LspSymbolKind::from(entry.kind);
    symbol.container_name = entry.container.clone();
    symbol.location = OneOf::Left(location(uri, entry));
    symbol
}

/// The refusal for a catalog that cannot prove a whole answer.
fn refusal(snapshot: &AnalysisSnapshot, catalog: &SymbolCatalog) -> Option<WorkspaceSymbolRefusal> {
    if !snapshot.whole_project_answers_allowed() {
        let reason = snapshot
            .whole_project_refusal()
            .unwrap_or("the project file table is not proven complete");
        return Some(WorkspaceSymbolRefusal {
            message: format!(
                "refused a workspace symbol answer: {reason}. `workspace/symbol` has no \
                 isIncomplete flag, so no partial list is returned; run the `arkts.reloadProject` command (`workspace/executeCommand`) \
                 (or raise the configured project budget) and retry."
            ),
        });
    }
    if catalog.complete() {
        return None;
    }
    let gaps = catalog
        .gaps
        .iter()
        .take(4)
        .map(|gap| format!("{}: {}", gap.code, gap.message))
        .collect::<Vec<_>>()
        .join("; ");
    let stop = match catalog.stop {
        Some(crate::analysis::SymbolIndexStop::Cancelled) => "the index build was cancelled",
        Some(crate::analysis::SymbolIndexStop::Timeout) => "the index build hit its deadline",
        None if catalog.truncated => "the index hit a file or declaration budget",
        None => "the declaration index is incomplete",
    };
    Some(WorkspaceSymbolRefusal {
        message: format!(
            "refused a workspace symbol answer: {stop}{}. `workspace/symbol` has no \
             isIncomplete flag, so no partial list is returned; raise the project/symbol \
             budget (or run the `arkts.reloadProject` command via `workspace/executeCommand`) and retry.",
            if gaps.is_empty() {
                String::new()
            } else {
                format!(" ({gaps})")
            }
        ),
    })
}

/// The file row's URI, parsed once at the protocol edge.
fn file_uri(file: &CatalogFile) -> Option<Uri> {
    file.uri.parse().ok()
}

/// The full location of one catalog entry.
///
/// The range is the UTF-16 range retained with the declaration row, so this
/// projection reads no source and parses no file: a held catalog answers a
/// non-resolve client from memory even for a dependency or SDK declaration.
fn location(uri: Uri, entry: &CatalogEntry) -> Location {
    Location {
        uri,
        range: lsp_range(entry.declaration_utf16),
    }
}

/// The protocol spelling of one retained UTF-16 range.
fn lsp_range(range: SymbolUtf16Range) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position {
            line: range.start_line,
            character: range.start_character,
        },
        end: lsp_types::Position {
            line: range.end_line,
            character: range.end_character,
        },
    }
}

/// The versioned `data` envelope carried by an initial workspace symbol.
#[derive(Clone, Debug)]
struct Envelope {
    revision: u64,
    file: std::path::PathBuf,
    selection_start: u32,
    selection_end: u32,
    kind: crate::analysis::SymbolKind,
    name: String,
}

impl Envelope {
    fn decode(value: &Value) -> Option<Envelope> {
        let object = value.as_object()?;
        let version = object.get("v")?.as_u64()?;
        if version != DATA_VERSION {
            return None;
        }
        Some(Envelope {
            revision: object.get("revision")?.as_u64()?,
            file: Path::new(object.get("file")?.as_str()?).to_path_buf(),
            selection_start: u32::try_from(object.get("selectionStart")?.as_u64()?).ok()?,
            selection_end: u32::try_from(object.get("selectionEnd")?.as_u64()?).ok()?,
            kind: crate::analysis::SymbolKind::from_name(object.get("kind")?.as_str()?)?,
            name: object.get("name")?.as_str()?.to_owned(),
        })
    }
}

/// The `data` payload for one initial symbol.
/// The `data` payload for one initial symbol.
///
/// A bounded answer carries the cut in every envelope (`bounded`), because the
/// request has no protocol-level field for it: a client reading `data` can tell
/// a ranked prefix from the whole answer. Resolve ignores unknown envelope keys.
fn encode_data(revision: u64, entry: &CatalogEntry, bounded: Option<Bounded>) -> Value {
    let mut data = json!({
        "v": DATA_VERSION,
        "revision": revision,
        "file": entry.identity.file.to_string_lossy(),
        "selectionStart": entry.identity.selection_start,
        "selectionEnd": entry.identity.selection_end,
        "kind": entry.kind.as_str(),
        "name": entry.name,
    });
    if let Some(bounded) = bounded {
        data["bounded"] = json!({
            "limit": bounded.limit,
            "matched": bounded.matched,
        });
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::SymbolKind;
    use crate::text::TextRange;

    fn entry() -> CatalogEntry {
        let selection = TextRange::new(4u32.into(), 8u32.into());
        CatalogEntry {
            file: 0,
            identity: DeclarationIdentity {
                file: std::path::PathBuf::from("/p/a.ets"),
                selection_start: 4,
                selection_end: 8,
                kind: SymbolKind::Class,
            },
            name: "User".to_string(),
            container: None,
            kind: SymbolKind::Class,
            declaration: TextRange::new(0u32.into(), 20u32.into()),
            selection,
            declaration_utf16: SymbolUtf16Range {
                start_line: 0,
                start_character: 0,
                end_line: 0,
                end_character: 20,
            },
            selection_utf16: SymbolUtf16Range {
                start_line: 0,
                start_character: 4,
                end_line: 0,
                end_character: 8,
            },
        }
    }

    #[test]
    fn the_data_envelope_round_trips() {
        let entry = entry();
        let value = encode_data(7, &entry, None);
        let decoded = Envelope::decode(&value).expect("decoded");
        assert_eq!(decoded.revision, 7);
        assert_eq!(decoded.file, std::path::PathBuf::from("/p/a.ets"));
        assert_eq!(decoded.selection_start, 4);
        assert_eq!(decoded.selection_end, 8);
        assert_eq!(decoded.kind, SymbolKind::Class);
        assert_eq!(decoded.name, "User");
        assert_eq!(decoded.file, entry.identity.file);
        assert_eq!(decoded.selection_start, entry.identity.selection_start);
        assert_eq!(decoded.selection_end, entry.identity.selection_end);
        assert!(
            value.get("bounded").is_none(),
            "an unbounded answer has no cut to report"
        );
    }

    #[test]
    fn a_bounded_answer_reports_the_cut_in_every_envelope() {
        let entry = entry();
        let value = encode_data(
            7,
            &entry,
            Some(Bounded {
                limit: DEFAULT_SYMBOL_LIMIT,
                matched: DEFAULT_SYMBOL_LIMIT + 9,
            }),
        );
        assert_eq!(
            value["bounded"],
            json!({"limit": DEFAULT_SYMBOL_LIMIT, "matched": DEFAULT_SYMBOL_LIMIT + 9})
        );
        // Resolve reads the identity keys only: the marker never changes a
        // resolution answer.
        assert!(Envelope::decode(&value).is_some());
    }

    #[test]
    fn hostile_or_future_data_is_rejected() {
        assert!(Envelope::decode(&json!({})).is_none());
        assert!(Envelope::decode(&json!({"v": 99})).is_none());
        assert!(Envelope::decode(&json!("not an object")).is_none());
    }
}
