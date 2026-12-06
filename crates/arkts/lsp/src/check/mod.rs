//! The independent project checker: the analysis kernel's second consumer,
//! beside the LSP adapter (`docs/arkts-lsp.md`, architecture §13).
//!
//! ```text
//! analysis::diagnostics(snapshot, FileId, CheckProfile)
//!               ├── server adapter: URI + UTF-16 + pull result id
//!               └── check:          path + line/column + human/short/JSON/SARIF + exit code
//! ```
//!
//! [`CheckSession`] owns one analysis host and one read budget.
//! [`CheckSession::run`] preloads the project (the roadmap R1 enumeration →
//! import closure → one atomic input transaction), plans a **module-SCC
//! schedule** over the enumerated targets ([`schedule`]), then checks one
//! group at a time with the group's targets spread over at most
//! [`CheckSession::parallelism`] workers, diagnosing each target
//! through the protocol-free `analysis::check::diagnostics` entry. Diagnostics
//! are sorted by path, then byte offset, then code, then message, so identical
//! disk state renders byte-identical output under any bound and any group
//! order: the schedule decides *when* a target is checked, never *where* its
//! diagnostic lands, nothing here reads a clock, and no `HashMap` iteration
//! order reaches the report.
//!
//! # What this module deliberately is not
//!
//! * **No LSP and no cache of an answer.** No `lsp_types` value crosses this
//!   API; a file is diagnosed from its published input through the `FileId`
//!   entry, the same entry an open document takes. A [`CheckSession::run`]
//!   re-enumerates, re-reads, re-parses and re-plans (`R2-QUERY-CACHE` is the
//!   registered residual for per-target answers).
//! * **No watch loop.** The target set is one observation of the disk, and the
//!   checker never claims the disk is current. The one long-lived shape it
//!   offers is [`workspace::CheckWorkspace`]: a host reused across rounds, used
//!   only by `hapx check --watch`, which publishes one classified batch
//!   ([`workspace::Invalidation`]) into it and re-reports. A caller sharing a
//!   host with the server's watcher passes its degraded fact in
//!   ([`CheckSession::with_watcher_degraded`]) so the report stays honest about
//!   held events.
//!
//! # Scheduling, the bound, and per-group release (architecture §13)
//!
//! [`CheckSession::schedule`] is one [`ScheduleGroup`] per strongly-connected
//! component of the module graph restricted to the check targets, ordered
//! dependency-first with ties by the group's first target path; a cycle is one
//! group, which is what makes this an SCC schedule rather than a topological
//! sort. [`CheckSession::with_parallelism`] sets the bound (default: the
//! machine's parallelism, capped; an explicit bound is clamped to
//! `1..=`[`MAX_PARALLELISM`] and the clamped value is
//! what [`CheckSession::parallelism`] reports). The bound is structural — a
//! group spawns `min(bound, group size)` workers — and observed from three
//! sides: [`CheckSession::max_in_flight`], [`CheckSession::worker_threads`] and
//! [`CheckSession::joined_workers`], whose **rendezvous** releases the group
//! only once every worker has arrived, so the group is checked at full width
//! rather than merely spawned that wide.
//!
//! A group's state is owned by one workspace and released when the group
//! completes ([`CheckSession::released_groups`]); what crosses the boundary is a
//! `CheckDiagnostic` — plain data — never a CST, a body or an inference
//! ([`CheckSession::peak_group_targets`]). Planning is chunked, so the project's
//! CST is never resident in full while the graph is read
//! ([`CheckSession::planning_chunks`], [`CheckSession::peak_planning_modules`]).
//!
//! [`ScheduleGroup`]: schedule::ScheduleGroup
//!
//! # Targets versus analysis inputs
//!
//! The target set is exactly the loader's published file table for **project
//! sources** ([`ProjectLoad::targets`]). The SDK tree and `oh_modules` packages
//! are *analysis inputs*, never diagnostic targets — the loader reads them so
//! imports and types resolve, and they stay out of the enumeration
//! (`docs/arkts-lsp.md`: `依赖库和 SDK 默认作为分析输入，不对其源码进行全量诊断`).
//! A dependency file the closure read stays out of `diagnostics`;
//! `tests/checker/syntax.rs` pins that a damaged `oh_modules` source is loaded
//! and not reported.
//!
//! # Line and column unit
//!
//! `human`, `short`, the JSON `line`/`column` fields and SARIF's
//! `region.startColumn` are **1-based**, and a column counts **UTF-16 code
//! units** from the start of its line — the unit LSP positions use, so a
//! checker column and an editor column for the same byte offset agree (design
//! §5.2 rule 2). SARIF declares this with `run.columnKind: "utf16CodeUnits"`.
//! Lines split on `\n`; a preceding `\r` belongs to the line it terminates, so
//! CRLF files need no special case. The JSON entry also carries `offset`, the
//! **0-based byte offset** of the diagnostic start — the anchor the stable sort
//! uses — repeated in SARIF as `properties.offset`. Machine documents keep the
//! start-only contract: the half-open range and source excerpt are internal
//! [`CheckDiagnostic`] facts for the human block ([`crate::check::render`]) and
//! are never serialized.
//!
//! # Honest incompleteness
//!
//! [`CheckReport::is_complete`] is false when the read budget truncated the
//! load; a named target has no published text or parse config (unreadable file,
//! budget stop) or the counts disagree; an input read failed
//! ([`CheckReport::failures`]); the host is watcher-degraded
//! ([`CheckReport::watcher_degraded`], cleared by an explicit reload); the run's
//! cancellation token stopped it early ([`CheckReport::cancelled`], and a
//! cancelled target is *not* also listed unreadable); or the profile reaches an
//! API-gated rule while SDK packages were indexed but no `compileSdkLevel` was
//! readable ([`ApiGate::UnknownLevel`]).
//!
//! A truncated, unreadable or failed run still reports every diagnostic it
//! found and never answers "clean" for a target it never read or a rule it never
//! ran. Completeness is about reads and gates, not sources: a project whose
//! source root does not exist is a *complete* run with `targets: 0`, and its soft
//! issues (missing source root, missing optional manifest) travel in the report
//! and are printed on stderr — no diagnostic is invented for them.
//!
//! # The SDK API level, and when it makes a report incomplete
//!
//! Only [`CheckProfile::Full`] reaches the ArkUI API-level gates, and
//! [`CheckProfile::reaches_api_gated_rules`] decides. The report carries
//! [`ApiGate`], one of four states, and the exit code follows it:
//!
//! | State | Meaning | Complete? |
//! | --- | --- | --- |
//! | [`ApiGate::Applied`] | a level was read; the gated rules ran | yes |
//! | [`ApiGate::NotRequired`] | the profile reaches no gated rule | yes |
//! | [`ApiGate::Unavailable`] | no SDK package was indexed; the absent environment is announced on stderr | yes |
//! | [`ApiGate::UnknownLevel`] | packages indexed, no level readable, profile reaches a gated rule | **no** (exit 3) |
//!
//! The term is deliberately not "any unknown level is exit 3": a profile that
//! cannot use the level stays complete (the CLI still says the metadata is
//! unreadable), and an SDK that declares no package is the pre-existing
//! "analysis environment unknown" state — announced, exit unchanged. In every
//! format the incompleteness is observable: exit 3 for `human`, `short`, `json`
//! and `sarif` alike, the reason on stderr, `json` names it in `apiGate`, and
//! `sarif` sets `invocations[].executionSuccessful` to `false` and lists the
//! reasons under `toolExecutionNotifications`. `human` and `short` stdout stay
//! the pure diagnostic list.
//!
//! # What is deliberately deferred
//!
//! Each gap is a registered residual: no cache or incremental re-check
//! (`R2-QUERY-CACHE`); no watch mode (a degraded policy is passed in); no SARIF
//! *upload* (`sarif` renders the log, publishing nothing); `Semantic`/`Full`
//! maturity (a type-level construct outside the documented subset fails closed,
//! never passes — `R5-CHECK-SEMANTIC-MATURITY`); and no real-project run yet
//! (`R5-CHECK-REAL-PROJECT`). Cancellation is cooperative: a [`CancelToken`]
//! stops the run at checkpoints the checker owns (discovery, SDK scan, load,
//! planning chunks, each group and target, and the stage boundaries of one
//! diagnosis), the report carries [`CheckReport::cancelled`] so the run exits 3,
//! a load the token stopped publishes no generation, and the covered granularity
//! is pinned by `R5-CHECK-CANCEL-COVERAGE`.
//!
//! # The CLI contract
//!
//! `src/bin/arkts_check.rs` is a thin adapter over [`session`], [`render`] and
//! [`cli`]; its module docs carry the full flag and format contract. Exit codes:
//! `0` complete with nothing at or above the fail-on threshold; `1` complete
//! with at least one such diagnostic; `2` usage or project-discovery error
//! (message on stderr, stdout empty, no panic); `3` reserved — internal failure
//! or an incomplete report (cancelled run, truncated load, unreadable target,
//! failed input read).

pub mod batch;
pub mod cli;
pub mod config;
pub mod excerpt;
pub mod observer;
pub mod render;
pub mod sarif;
pub mod schedule;
pub mod session;
pub mod workspace;

pub use crate::analysis::check::{CheckProfile, Stage};
pub use crate::cancel::CancelToken;
pub use batch::{DEFAULT_PARALLELISM, default_parallelism};
pub use cli::{
    EXIT_DIAGNOSTICS, EXIT_INTERNAL, EXIT_OK, EXIT_USAGE, FailOn, exit_code, incomplete_warnings,
    project_issue_warnings, sdk_warnings, warnings,
};
pub use excerpt::{
    DiagnosticSpan, EXCERPT_CONTEXT_LINES, ExcerptSegment, MAX_BLOCK_LINES, SourceExcerpt,
    SourcePosition,
};
pub use observer::{CheckEvent, CheckObserver, CheckPhase, CheckSummary, TargetOutcome};
pub use render::{Format, JSON_SCHEMA, api_gate_name, render};
pub use sarif::{SARIF_SCHEMA, SARIF_VERSION, render_sarif};
pub use schedule::{PLANNING_CHUNK_TARGETS, ScheduleGroup};
pub use session::{ApiGate, CheckDiagnostic, CheckError, CheckIssue, CheckReport, CheckSession};
pub use workspace::{
    ChangeBatch, CheckWorkspace, CheckWorkspaceConfig, EnvironmentIdentity, Invalidation, SdkWork,
    WorkspaceRound,
};
