//! The layered interaction SLO harness for.
//!
//! It generates (or reuses) a versioned scale corpus, launches the real
//! `hapx serve lsp --experimental` child, drives every capability the contract
//! names that the hermetic corpus can exercise, and writes one machine-readable
//! report plus its Markdown rendering.
//!
//! ```text
//! cargo build --release -p hapx
//! cargo run -p arkts-lsp --release --example scale_slo_bench -- \
//!     --binary ../../target/release/hapx --corpus-size 1m \
//!     --corpus-root /tmp/hapx-perf/corpus-1m --out /tmp/hapx-perf/reports
//! ```
//!
//! # What it measures, and on which clock
//!
//! The `editor_end_to_end` clock is this process's send → response-read time:
//! the one clock the 80/150 envelope judges. It is a **client round-trip** —
//! transport, prepare, queue, compute, serialize, write and the response read.
//! It contains no editor trigger, debounce or presentation; that UI timing is
//! /'s acceptance, and this harness never labels its round-trip as it. A
//! debug binary given `--trace-dir` also records the server's `receive → write`
//! and `start → compute_end` brackets; those become separate cells on their own
//! clocks. A release binary records no trace, so those two clocks are reported
//! as unavailable with that reason — never as zero and never folded into the
//! client clock.
//!
//! # Reference machine and audit samples
//!
//! `--reference-machine` requires an explicit `--reference-profile PATH`, probes
//! the live host and the measured binary's own `--version` build profile, and
//! refuses (non-zero, every mismatched field named) instead of trusting the
//! flag: a release harness pointed at a debug server is not a release
//! measurement. `--record-reference-profile PATH` writes an
//! `UNREVIEWED` declaration that cannot verify until a person reviews and
//! commits it. A cell that exceeds the 80 ms threshold, fails, is cancelled or
//! fails its oracle keeps its raw samples in the report, capped with an explicit
//! truncation fact.
//!
//! # Cold and warm
//!
//! `--cold` fresh processes measure `T_first_usable` (the first answered
//! request after `initialize`) and `T_ready` (the first answered pull
//! diagnostic). They are written as cold phases, never into the warm cells.
//! Every warm cell is a repeated request inside one ready session, and the
//! edit-after cells are the first request after a real `didChange`.
//!
//! # The SamplePage.ets:21 sequence
//!
//! The page is a hermetic stand-in under `pages/` with the anchor on line 21.
//! The harness drives the contract's `S`, `Sa`, `Sam`, `Samp` and full-token
//! prefixes, both as a hot repeat and as the first request after each
//! per-character edit.
//!
//! # What it deliberately does not do
//!
//! It changes no production algorithm and judges nothing it did not measure: a
//! capability with no cell stays in the denominator as a zero-cell row, a cell
//! below the frozen sample floor is `unjudged` with the shortfall, and a cell the
//! contract assigns no 80/150 verdict is `not_judged`, not a pass. It does not
//! run formatting (the harness has no formatting probe; owns the fmt
//! parent).

#[path = "scale_slo_bench/workloads.rs"]
mod scale_workloads;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use lsp_server::Message;
use serde_json::{Value, json};

use arkts_lsp::metrics::report::workload_hash;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::arkui;
use arkts_lsp_test_support::candidate_oracle::{CandidateOracle, CandidateVerdict};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::interaction_slo::{
    Budgets, Capability, Clock, ColdPhase, Collector, CorpusRef, Identity, Judgement, MemoryReport,
    MemoryRow, PrefixRow, Repeats, ReportExtras, Sample, Series, Temperature, WorkloadPage,
    judge_cold_phase, judge_samples,
};
use arkts_lsp_test_support::performance::{self, CHILD_WAIT, Session, rss_of_process};
use arkts_lsp_test_support::protocol;
use arkts_lsp_test_support::protocol_trace;
use arkts_lsp_test_support::reference_machine::{
    CACHE_INDEX_MODE, HostFacts, MachineProfile, MeasuredBinary, SDK_CONFIG_MODE, VerifiedProfile,
};
use arkts_lsp_test_support::scale_corpus::{ScaleCorpus, ScaleManifest, ScaleSize};

/// The request id every probe in this harness starts from.
const ID_BASE: i32 = 100_000;
/// The anchor line (0-based) of the `Sam` prefix: the contract's line 21.
const PREFIX_LINE: u32 = 20;
/// The `Sam` anchor's 0-based column.
const PREFIX_COLUMN: u32 = 2;

/// The page stand-in the capability probes anchor in.
const PAGE_RELATIVE: &str = "modules/feature_01/src/main/ets/pages/SamplePage.ets";
/// The page's sibling declaration file.
const MODEL_RELATIVE: &str = "modules/feature_01/src/main/ets/pages/SampleModel.ets";
/// The page's sibling enum file.
const KIND_RELATIVE: &str = "modules/feature_01/src/main/ets/pages/SampleCategory.ets";
/// The workload fixture's hermetic SDK declarations, relative to the corpus
/// root. They are written with the page fixture (not by the versioned generator,
/// whose manifest hash must not move), and installed into the session's
/// registered toolchain so `@kit.ScaleKit` resolves to a real declaration.
const SDK_OHOS_REL: &str = "sdk/openharmony/ets/api/@ohos.scale.d.ts";
/// The kit barrel the page imports, relative to the corpus root.
const SDK_KIT_REL: &str = "sdk/openharmony/ets/kits/@kit.ScaleKit.d.ts";
/// The `@ohos.scale` declaration text.
const SDK_OHOS_TEXT: &str = "export declare const ZqSdkApiMarker: number;\n\
     export declare class ZqSdkApiClass {\n\
     \x20 zqSdkApiMember(): number;\n\
     }\n";
/// The `@kit.ScaleKit` barrel text.
const SDK_KIT_TEXT: &str = "import { ZqSdkApiMarker, ZqSdkApiClass } from '@ohos.scale';\n\
     export { ZqSdkApiMarker, ZqSdkApiClass };\n";

const ARKUI_SDK: [(&str, &str); 4] = [
    (arkui::TEXT_DTS_REL, arkui::TEXT_DTS),
    (arkui::COMMON_DTS_REL, arkui::COMMON_DTS),
    (arkui::ENUMS_DTS_REL, arkui::ENUMS_DTS),
    (
        arkui::RELATIVE_CONTAINER_DTS_REL,
        arkui::RELATIVE_CONTAINER_DTS,
    ),
];

fn sdk_overlay_files() -> impl Iterator<Item = (String, &'static str)> {
    [
        (SDK_OHOS_REL.to_owned(), SDK_OHOS_TEXT),
        (SDK_KIT_REL.to_owned(), SDK_KIT_TEXT),
    ]
    .into_iter()
    .chain(
        ARKUI_SDK
            .into_iter()
            .map(|(path, text)| (format!("sdk/{path}"), text)),
    )
}

fn input_hash<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut descriptor = String::new();
    for (path, text) in files {
        descriptor.push_str(&format!("{}:{path}{}:{text}", path.len(), text.len()));
    }
    workload_hash(&descriptor)
}

fn sdk_overlay_hash() -> String {
    let files: Vec<_> = sdk_overlay_files().collect();
    input_hash(files.iter().map(|(path, text)| (path.as_str(), *text)))
}

fn page_overlay_hash() -> String {
    input_hash([
        (PAGE_RELATIVE, PAGE),
        (MODEL_RELATIVE, MODEL),
        (KIND_RELATIVE, KIND),
        (RAWFILE_RELATIVE, RAWFILE_TEXT),
        (
            "mutation-policy",
            "prefix-local-position-witness-v1;lifecycle-marker-v1;cancel-response-v1",
        ),
    ])
}

/// The rawfile the `$rawfile` completion anchor completes against, relative to
/// the project root.
const RAWFILE_RELATIVE: &str = "modules/feature_01/src/main/resources/rawfile/assets/logo.txt";
const RAWFILE_TEXT: &str = "logo";

/// The page stand-in. Line 21 is exactly `  Sam`, the contract's anchor.
const PAGE: &str = r#"import { SampleStatus } from "./SampleModel";
import { SampleCategory } from "./SampleCategory";
import { SampleStatus, } from "./SampleModel";
import { SampleCategory } from "./SampleCategory";

export class SampleRecord {
  readonly id: number = 1;
  status: SampleStatus = SampleStatus.Draft;
  kind: SampleCategory = SampleCategory.Primary;
  idOf(): number {
    return this.id;
  }
}

@Entry
@Component
struct SamplePage {
  private record: SampleRecord = new SampleRecord();
  aboutToAppear(): void {
    const status: SampleStatus = this.record.status;
  Sam
    this.record.
  }
  build() {
    Column() {
      Text("record").
    }
  }
}

export function summarize(record: SampleRecord): string {
  return record.idOf().toString();
}

summarize(new SampleRecord());

const rawfileText = $rawfile('assets/lo');

function sdkNavigationProbe(): ZqSdkApiClass {
  return new ZqSdkApiClass();
}

// The hermetic SDK declaration the navigation probe resolves into.
import { ZqSdkApiClass } from '@kit.ScaleKit';
"#;

/// The sibling declaration file the cross-file probes resolve into.
const MODEL: &str = "export enum SampleStatus { Draft = 0, Issued = 1, Expired = 2 }\n\
     export enum SampleKind { Alpha = 0, Beta = 1 }\n";
/// The sibling enum file the path completion lands in.
const KIND: &str = "export enum SampleCategory { Primary = 0, Secondary = 1 }\n";

/// One run's options.
struct Options {
    binary: PathBuf,
    corpus_size: ScaleSize,
    corpus_root: PathBuf,
    out: PathBuf,
    rounds: u32,
    requests: u32,
    cold: u32,
    prefix_requests: u32,
    heavy_requests: u32,
    pressure_declarations: usize,
    reference_machine: bool,
    reference_profile: Option<PathBuf>,
    record_reference_profile: Option<PathBuf>,
    /// `--fail-on-incomplete`: a non-clean verdict (including missing or
    /// unjudged evidence) fails the run, not just a `missed` cell.
    fail_on_incomplete: bool,
    trace_dir: Option<PathBuf>,
    cold_only: bool,
    workloads_only: bool,
    fail_on_miss: bool,
}

fn usage() -> String {
    "usage: scale_slo_bench --binary PATH [--corpus-size 1m|5m|10m] [--corpus-root DIR] \
     [--out DIR] [--rounds N] [--requests N] [--cold N] [--prefix-requests N] \
     [--heavy-requests N] [--pressure-declarations 1..4096] [--reference-machine] [--reference-profile PATH] \
     [--record-reference-profile PATH] [--trace-dir DIR] [--cold-only] [--workloads-only] [--fail-on-miss] \
     [--fail-on-incomplete]\n\
     \n\
     --reference-machine requires --reference-profile PATH and refuses \
     (non-zero) unless the live host, the harness build profile, the measured binary's \
     own build profile and the measurement mode match it. \
     --reference-profile PATH names the private or CI-supplied profile to verify. \
     --record-reference-profile PATH writes the live host's declaration to PATH and \
     exits; it needs no --binary/--corpus-root, and it is written UNREVIEWED, so the \
     run refuses it until a person reviews it.\n"
        .to_owned()
}

fn parse_options() -> Result<Options, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("working directory: {error}"))?;
    prepare_options(parse_options_in(std::env::args().skip(1))?, &cwd)
}

fn resolve_binary(binary: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let path = if binary.is_absolute() {
        binary.to_path_buf()
    } else {
        cwd.join(binary)
    };
    let resolved = std::fs::canonicalize(&path)
        .map_err(|error| format!("--binary {}: {error}", path.display()))?;
    let metadata = std::fs::metadata(&resolved)
        .map_err(|error| format!("--binary {}: {error}", resolved.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "--binary {} is not a regular executable file",
            resolved.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "--binary {} has no executable permission",
                resolved.display()
            ));
        }
    }
    Ok(resolved)
}

fn prepare_options(mut options: Options, cwd: &Path) -> Result<Options, String> {
    if options.record_reference_profile.is_none() {
        options.binary = resolve_binary(&options.binary, cwd)?;
    }
    if !options.corpus_root.is_absolute() {
        options.corpus_root = cwd.join(options.corpus_root);
    }
    if !options.out.is_absolute() {
        options.out = cwd.join(options.out);
    }
    options.trace_dir = options.trace_dir.map(|path| {
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
    });
    Ok(options)
}

fn parse_options_in(arguments: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut binary = None;
    let mut corpus_size = ScaleSize::M1;
    let mut corpus_root = None;
    let mut out = None;
    let mut rounds = 5;
    let mut requests = 1_000;
    let mut cold = 20;
    let mut prefix_requests = 200;
    let mut heavy_requests = 10;
    let mut pressure_declarations = 64usize;
    let mut reference_machine = false;
    let mut reference_profile = None;
    let mut record_reference_profile = None;
    let mut trace_dir = None;
    let mut cold_only = false;
    let mut workloads_only = false;
    let mut fail_on_miss = false;
    let mut fail_on_incomplete = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let mut value = |name: &str| -> Result<String, String> {
            arguments
                .next()
                .ok_or_else(|| format!("missing value for {name}\n{}", usage()))
        };
        match argument.as_str() {
            "--binary" => binary = Some(PathBuf::from(value("--binary")?)),
            "--corpus-size" => {
                let label = value("--corpus-size")?;
                corpus_size = ScaleSize::from_label(&label)
                    .ok_or_else(|| format!("unknown corpus size {label:?}\n{}", usage()))?;
            }
            "--corpus-root" => corpus_root = Some(PathBuf::from(value("--corpus-root")?)),
            "--out" => out = Some(PathBuf::from(value("--out")?)),
            "--rounds" => {
                rounds = value("--rounds")?
                    .parse()
                    .map_err(|error| format!("--rounds: {error}"))?;
            }
            "--requests" => {
                requests = value("--requests")?
                    .parse()
                    .map_err(|error| format!("--requests: {error}"))?;
            }
            "--cold" => {
                cold = value("--cold")?
                    .parse()
                    .map_err(|error| format!("--cold: {error}"))?;
            }
            "--heavy-requests" => {
                heavy_requests = value("--heavy-requests")?
                    .parse()
                    .map_err(|error| format!("--heavy-requests: {error}"))?;
            }
            "--prefix-requests" => {
                prefix_requests = value("--prefix-requests")?
                    .parse()
                    .map_err(|error| format!("--prefix-requests: {error}"))?;
            }
            "--pressure-declarations" => {
                pressure_declarations = value("--pressure-declarations")?
                    .parse()
                    .map_err(|error| format!("--pressure-declarations: {error}"))?;
            }
            "--reference-machine" => reference_machine = true,
            "--reference-profile" => {
                reference_profile = Some(PathBuf::from(value("--reference-profile")?));
                reference_machine = true;
            }
            "--record-reference-profile" => {
                record_reference_profile =
                    Some(PathBuf::from(value("--record-reference-profile")?));
            }
            "--trace-dir" => trace_dir = Some(PathBuf::from(value("--trace-dir")?)),
            "--cold-only" => cold_only = true,
            "--workloads-only" => workloads_only = true,
            "--fail-on-miss" => fail_on_miss = true,
            "--fail-on-incomplete" => fail_on_incomplete = true,
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        }
    }
    // `--record-reference-profile` only writes the host declaration: it neither
    // measures a binary nor reads a corpus, so those two inputs stay optional.
    let recording = record_reference_profile.is_some();
    let binary = if recording {
        binary.unwrap_or_default()
    } else {
        binary.ok_or_else(|| format!("--binary is required\n{}", usage()))?
    };
    let corpus_root = if recording {
        corpus_root.unwrap_or_default()
    } else {
        corpus_root.ok_or_else(|| format!("--corpus-root is required\n{}", usage()))?
    };
    let out = out.unwrap_or_else(|| PathBuf::from("target/scale-slo"));
    if cold_only && workloads_only {
        return Err("--cold-only and --workloads-only are mutually exclusive".to_owned());
    }
    if !(1..=4096).contains(&pressure_declarations) {
        return Err(
            "--pressure-declarations must be in 1..=4096 (32 bounded documents)".to_owned(),
        );
    }
    if rounds == 0 || requests == 0 {
        return Err("--rounds and --requests must be positive".to_owned());
    }
    if reference_machine && record_reference_profile.is_some() {
        return Err(
            "--record-reference-profile writes a new declaration; do not combine it with \
             --reference-machine/--reference-profile in the same run"
                .to_owned(),
        );
    }
    Ok(Options {
        binary,
        corpus_size,
        corpus_root,
        out,
        rounds,
        requests,
        cold,
        prefix_requests,
        heavy_requests,
        pressure_declarations,
        reference_machine,
        reference_profile,
        record_reference_profile,
        trace_dir,
        cold_only,
        workloads_only,
        fail_on_miss,
        fail_on_incomplete,
    })
}

/// The precomputed anchors every probe uses.
struct Ctx {
    page_uri: String,
    page_path: PathBuf,
    anchors: BTreeMap<&'static str, (u32, u32)>,
}

impl Ctx {
    fn new(root: &Path) -> Ctx {
        let page_path = root.join(PAGE_RELATIVE);
        let mut anchors = BTreeMap::new();
        anchors.insert("hover", position_in(PAGE, "idOf", 0, 0));
        anchors.insert("definition_same", position_in(PAGE, "idOf", 1, 0));
        anchors.insert("definition_cross", position_in(PAGE, "SampleStatus", 0, 0));
        anchors.insert("highlight", position_in(PAGE, "record", 1, 0));
        anchors.insert("references", position_in(PAGE, "SampleRecord", 0, 0));
        anchors.insert("signature", position_in(PAGE, "summarize(", 1, 10));
        anchors.insert("member", position_in(PAGE, "this.record.\n", 0, 12));
        anchors.insert("arkui", position_in(PAGE, "Text(\"record\").", 0, 15));
        anchors.insert("import", position_in(PAGE, "SampleStatus, }", 0, 14));
        anchors.insert("path", position_in(PAGE, "\"./SampleCategory\"", 1, 4));
        // `$rawfile('assets/lo|')`: the caret sits after the typed segment, so
        // rawfile completion must offer the fixture's `assets/logo.txt`.
        anchors.insert(
            "rawfile",
            position_in(
                PAGE,
                "$rawfile('assets/lo",
                0,
                "$rawfile('assets/lo".len() as u32,
            ),
        );
        // `ZqSdkApiClass` in the return annotation: definition must land in the
        // hermetic SDK's declaration file, not in the page.
        anchors.insert(
            "sdk_member",
            position_in(PAGE, "): ZqSdkApiClass", 0, "): ".len() as u32),
        );
        Ctx {
            page_uri: path_to_uri(&page_path),
            page_path,
            anchors,
        }
    }

    fn at(&self, anchor: &str) -> (u32, u32) {
        *self
            .anchors
            .get(anchor)
            .unwrap_or_else(|| panic!("missing anchor {anchor}"))
    }
}

/// The position of `needle`'s `occurrence`, offset by `offset` UTF-16 units.
fn position_in(text: &str, needle: &str, occurrence: usize, offset: u32) -> (u32, u32) {
    let mut start = None;
    for (seen, (index, _)) in text.match_indices(needle).enumerate() {
        if seen == occurrence {
            start = Some(index);
            break;
        }
    }
    let start = start.unwrap_or_else(|| panic!("needle {needle:?} occurrence {occurrence}"));
    let before = &text[..start];
    let line = u32::try_from(before.matches('\n').count()).unwrap_or(0);
    let column = before.rsplit('\n').next().map_or(0, |tail| {
        u32::try_from(tail.encode_utf16().count()).unwrap_or(0)
    });
    (line, column + offset)
}

/// One capability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    CompletionScope,
    CompletionMember,
    CompletionImport,
    CompletionPath,
    CompletionResource,
    CompletionArkUi,
    CompletionResolve,
    Hover,
    DefinitionSameFile,
    DefinitionCrossFile,
    DefinitionSdk,
    Highlight,
    Signature,
    References,
    Rename,
    Symbols,
    Tokens,
    Diagnostics,
}

impl Kind {
    const ALL: [Kind; 18] = [
        Kind::CompletionScope,
        Kind::CompletionMember,
        Kind::CompletionImport,
        Kind::CompletionPath,
        Kind::CompletionResource,
        Kind::CompletionArkUi,
        Kind::CompletionResolve,
        Kind::Hover,
        Kind::DefinitionSameFile,
        Kind::DefinitionCrossFile,
        Kind::DefinitionSdk,
        Kind::Highlight,
        Kind::Signature,
        Kind::References,
        Kind::Rename,
        Kind::Symbols,
        Kind::Tokens,
        Kind::Diagnostics,
    ];

    const fn capability(self) -> Capability {
        match self {
            Kind::CompletionScope => Capability::CompletionScope,
            Kind::CompletionMember => Capability::CompletionMember,
            Kind::CompletionImport => Capability::CompletionImport,
            Kind::CompletionPath => Capability::CompletionPath,
            Kind::CompletionResource => Capability::CompletionResource,
            Kind::CompletionArkUi => Capability::CompletionArkUi,
            Kind::CompletionResolve => Capability::CompletionResolve,
            Kind::Hover => Capability::Hover,
            Kind::DefinitionSameFile => Capability::SameFileNavigation,
            Kind::DefinitionCrossFile => Capability::CrossFileNavigation,
            Kind::DefinitionSdk => Capability::SdkNavigation,
            Kind::Highlight => Capability::Highlight,
            Kind::Signature => Capability::SignatureHelp,
            Kind::References => Capability::References,
            Kind::Rename => Capability::Rename,
            Kind::Symbols => Capability::Symbols,
            Kind::Tokens => Capability::Tokens,
            Kind::Diagnostics => Capability::Diagnostics,
        }
    }

    fn build(self, ctx: &Ctx, id: i32, resolved: &Option<Value>) -> Message {
        let (line, character) = match self {
            Kind::CompletionScope => (PREFIX_LINE, PREFIX_COLUMN + 3),
            Kind::CompletionMember => ctx.at("member"),
            Kind::CompletionImport => ctx.at("import"),
            Kind::CompletionPath => ctx.at("path"),
            Kind::CompletionResource => ctx.at("rawfile"),
            Kind::CompletionArkUi => ctx.at("arkui"),
            Kind::Hover => ctx.at("hover"),
            Kind::DefinitionSameFile => ctx.at("definition_same"),
            Kind::DefinitionCrossFile => ctx.at("definition_cross"),
            Kind::DefinitionSdk => ctx.at("sdk_member"),
            Kind::Highlight => ctx.at("highlight"),
            Kind::Signature => ctx.at("signature"),
            Kind::References | Kind::Rename => ctx.at("references"),
            Kind::CompletionResolve | Kind::Symbols | Kind::Tokens | Kind::Diagnostics => (0, 0),
        };
        let position = json!({ "line": line, "character": character });
        match self {
            Kind::CompletionScope
            | Kind::CompletionMember
            | Kind::CompletionImport
            | Kind::CompletionPath
            | Kind::CompletionResource
            | Kind::CompletionArkUi => protocol::request(
                id,
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": ctx.page_uri },
                    "position": position,
                    "context": { "triggerKind": 1 },
                }),
            ),
            Kind::CompletionResolve => protocol::request(
                id,
                "completionItem/resolve",
                resolved
                    .clone()
                    .unwrap_or_else(|| json!({ "label": "Res" })),
            ),
            Kind::Hover => {
                protocol::hover_request(id, &ctx.page_uri, lsp_position(line, character))
            }
            Kind::DefinitionSameFile | Kind::DefinitionCrossFile | Kind::DefinitionSdk => {
                protocol::definition_request(id, &ctx.page_uri, lsp_position(line, character))
            }
            Kind::Highlight => protocol::request(
                id,
                "textDocument/documentHighlight",
                json!({ "textDocument": { "uri": ctx.page_uri }, "position": position }),
            ),
            Kind::Signature => protocol::request(
                id,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": ctx.page_uri }, "position": position }),
            ),
            Kind::References => {
                protocol::references_request(id, &ctx.page_uri, lsp_position(line, character), true)
            }
            Kind::Rename => protocol::rename_request(
                id,
                &ctx.page_path,
                lsp_position(line, character),
                "SampleRecord",
            ),
            Kind::Symbols => protocol::request(
                id,
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": ctx.page_uri } }),
            ),
            Kind::Tokens => protocol::request(
                id,
                "textDocument/semanticTokens/full",
                json!({ "textDocument": { "uri": ctx.page_uri } }),
            ),
            Kind::Diagnostics => protocol::request(
                id,
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": ctx.page_uri } }),
            ),
        }
    }

    /// The candidate oracle for a completion anchor, when this kind is one.
    ///
    /// Completion samples require a candidate backed by the workload's source
    /// or SDK declarations; an empty list cannot prove a successful query.
    fn candidate_oracle(self) -> Option<CandidateOracle> {
        Some(match self {
            Kind::CompletionScope => CandidateOracle::expects_containing(
                "SampleRecord",
                "the page declares `class SampleRecord` and the caret is after the `Sam` prefix",
            ),
            Kind::CompletionMember => CandidateOracle::expects(
                "idOf",
                "the page declares `SampleRecord.idOf` and types `record` as `SampleRecord` \
                 at the clean member position",
            ),
            Kind::CompletionImport => CandidateOracle::expects_containing(
                "SampleKind",
                "`SampleModel.ets` exports `SampleKind` beside `SampleStatus`",
            ),
            Kind::CompletionPath => CandidateOracle::expects_containing(
                "SampleCategory",
                "the page imports `./SampleCategory` and `SampleCategory.ets` exists beside it",
            ),
            Kind::CompletionResource => CandidateOracle::expects_containing(
                "logo",
                "`write_page` plants `resources/rawfile/assets/logo.txt` in the page's module",
            ),
            Kind::CompletionArkUi => CandidateOracle::expects(
                "fontSize",
                "the workload SDK declares callable Text returning TextAttribute with fontSize",
            ),
            _ => return None,
        })
    }

    /// One answer's oracle reading: the report's bit and, when the answer is a
    /// failure or unmeasured, the reason a report must carry.
    fn oracle_reading(self, value: &Value) -> OracleReading {
        let Some(oracle) = self.candidate_oracle() else {
            return OracleReading {
                verdict: Some(self.oracle(value)),
                reason: None,
            };
        };
        match oracle.judge(&completion_labels(value), completion_complete(value)) {
            CandidateVerdict::Passed { .. } => OracleReading {
                verdict: Some(true),
                reason: None,
            },
            CandidateVerdict::Failed { reason } => OracleReading {
                verdict: Some(false),
                reason: Some(reason),
            },
            CandidateVerdict::Unjudged { reason } => OracleReading {
                verdict: None,
                reason: Some(reason),
            },
        }
    }

    /// The non-completion oracle. A completion kind answers through
    /// [`Kind::candidate_oracle`] instead.
    fn oracle(self, value: &Value) -> bool {
        match self {
            Kind::CompletionScope
            | Kind::CompletionMember
            | Kind::CompletionImport
            | Kind::CompletionPath
            | Kind::CompletionResource
            | Kind::CompletionArkUi => false,
            Kind::CompletionResolve => value.get("label").is_some() || value.is_object(),
            Kind::Hover => hover_contains(value, "idOf"),
            Kind::DefinitionSameFile => location_file(value, "SamplePage.ets"),
            Kind::DefinitionCrossFile => location_file(value, "SampleModel.ets"),
            Kind::DefinitionSdk => location_in_sdk(value),
            Kind::Highlight => array_len(value) > 0,
            Kind::Signature => value
                .get("signatures")
                .and_then(Value::as_array)
                .is_some_and(|signatures| !signatures.is_empty()),
            Kind::References => array_len(value) > 0,
            Kind::Rename => {
                value.get("changes").is_some() || value.get("documentChanges").is_some()
            }
            Kind::Symbols => array_len(value) > 0,
            Kind::Tokens => value
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(|data| !data.is_empty()),
            Kind::Diagnostics => value.get("kind").is_some() || value.get("items").is_some(),
        }
    }
}

/// A completion request at an explicit page position, for the prefix sequence
/// whose caret moves with the typed text.
fn completion_at(ctx: &Ctx, id: i32, line: u32, character: u32) -> Message {
    protocol::request(
        id,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": ctx.page_uri },
            "position": { "line": line, "character": character },
            "context": { "triggerKind": 1 },
        }),
    )
}

fn lsp_position(line: u32, character: u32) -> lsp_types::Position {
    lsp_types::Position { line, character }
}

/// One answer's oracle reading.
struct OracleReading {
    /// The report's oracle bit; `None` means the anchor measured nothing.
    verdict: Option<bool>,
    /// The reason a failed or unmeasured answer must carry into the report.
    reason: Option<String>,
}

/// Every candidate label an answer carried.
fn completion_labels(value: &Value) -> Vec<String> {
    let items: Vec<Value> = match value {
        Value::Array(items) => items.clone(),
        Value::Object(_) => value
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| {
            item.get("filterText")
                .or_else(|| item.get("label"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .collect()
}

/// The engine's own completeness bit; a bare array answer carries none and is
/// treated as complete.
fn completion_complete(value: &Value) -> bool {
    value
        .get("isIncomplete")
        .and_then(Value::as_bool)
        .is_none_or(|incomplete| !incomplete)
}

fn hover_contains(value: &Value, expected: &str) -> bool {
    fn marked_string(value: &Value, expected: &str) -> bool {
        value
            .as_str()
            .or_else(|| value.get("value").and_then(Value::as_str))
            .is_some_and(|text| text.contains(expected))
    }
    match value.get("contents") {
        Some(Value::Array(items)) => items.iter().any(|item| marked_string(item, expected)),
        Some(contents) => marked_string(contents, expected),
        None => false,
    }
}

fn array_len(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

fn location_file(value: &Value, file: &str) -> bool {
    let locations = match value {
        Value::Array(items) => items.clone(),
        Value::Object(_) => vec![value.clone()],
        _ => Vec::new(),
    };
    locations.iter().any(|location| {
        location
            .get("uri")
            .and_then(Value::as_str)
            .is_some_and(|uri| uri.ends_with(file))
    })
}

/// Whether a definition answer lands in an installed SDK declaration: a `.d.ts`
/// under the SDK tree, not the page and not the project's own files.
fn location_in_sdk(value: &Value) -> bool {
    let locations = match value {
        Value::Array(items) => items.clone(),
        Value::Object(_) => vec![value.clone()],
        _ => Vec::new(),
    };
    locations.iter().any(|location| {
        location
            .get("uri")
            .and_then(Value::as_str)
            .is_some_and(|uri| uri.ends_with(".d.ts") && uri.contains("/openharmony/"))
    })
}

/// The hand-written workload fixture's counts, so the report's corpus reference
/// is the tree that was actually measured and not only the generator's manifest.
fn workload_page() -> WorkloadPage {
    let lines: u64 = [PAGE, MODEL, KIND]
        .iter()
        .map(|text| u64::try_from(text.matches('\n').count()).unwrap_or(0))
        .sum();
    let bytes: u64 = [PAGE, MODEL, KIND]
        .iter()
        .map(|text| u64::try_from(text.len()).unwrap_or(0))
        .sum();
    WorkloadPage {
        relative: PAGE_RELATIVE.to_owned(),
        files: 3,
        lines,
        bytes,
    }
}

/// Write the page stand-in and its siblings, and verify the anchor line.
/// Copy the corpus's hermetic SDK stub into the session's registered toolchain.
///
/// The corpus writes its SDK declarations under `<corpus_root>/sdk/openharmony/`
/// (the completion corpus loads them directly), but a real `hapx serve lsp`
/// session reads the **registered toolchain's** platform directory — an empty
/// SDK holding only `sdk-pkg.json` unless something installs a tree into it.
/// Without this copy the SLO session has no SDK declaration at all, so SDK
/// navigation could not be measured and the "no SDK surface" reason would be a
/// fixture artifact rather than a fact about the server.
fn install_corpus_sdk(corpus_root: &Path, sdk_root: &Path) -> Result<(), String> {
    // Reused corpora may contain unrelated declarations. Install exactly the
    // versioned overlay whose paths and bytes the report identifies.
    let files = sdk_overlay_files()
        .map(|(relative, expected)| {
            let source = corpus_root.join(&relative);
            let bytes = std::fs::read(&source)
                .map_err(|error| format!("read {}: {error}", source.display()))?;
            if bytes != expected.as_bytes() {
                return Err(format!("workload SDK input changed: {}", source.display()));
            }
            Ok((relative, bytes))
        })
        .collect::<Result<Vec<_>, String>>()?;
    for (relative, bytes) in files {
        let destination = sdk_root.join(relative.strip_prefix("sdk/").expect("SDK overlay path"));
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&destination, bytes)
            .map_err(|error| format!("write {}: {error}", destination.display()))?;
    }
    Ok(())
}

fn write_page(root: &Path) -> Result<(), String> {
    for (relative, text) in [
        (PAGE_RELATIVE, PAGE),
        (MODEL_RELATIVE, MODEL),
        (KIND_RELATIVE, KIND),
    ] {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, text)
            .map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    // The `$rawfile('assets/lo|')` anchor completes against this file: the
    // resource index reads the module's published `rawfile/` files, so the
    // fixture must really contain the segment being completed.
    for (relative, text) in sdk_overlay_files() {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, text)
            .map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    let rawfile = root.join(RAWFILE_RELATIVE);
    if let Some(parent) = rawfile.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&rawfile, RAWFILE_TEXT)
        .map_err(|error| format!("write {}: {error}", rawfile.display()))?;
    let line = PAGE.lines().nth(PREFIX_LINE as usize).unwrap_or_default();
    if line != "  Sam" {
        return Err(format!(
            "the page anchor moved: line {} is {line:?}, expected \"  Sam\"",
            PREFIX_LINE + 1
        ));
    }
    Ok(())
}

/// Generate or reuse the corpus, returning its manifest and how it was
/// obtained.
fn ensure_corpus(size: ScaleSize, root: &Path) -> Result<(ScaleManifest, &'static str), String> {
    ScaleCorpus::ensure(size, root)
        .map(|(manifest, reused)| (manifest, if reused { "reused" } else { "generated" }))
        .map_err(|error| format!("write corpus {}: {error}", root.display()))
}

/// Run one timed cell.
/// The join state one measured run accumulates.
///
/// The request-id → capability index is what the debug trace is joined with, and
/// `reasons` keeps the first oracle reading per capability so a failed or
/// unmeasured anchor is explained in the report instead of only counted.
#[derive(Default)]
struct TraceJoin {
    index: protocol_trace::RequestIndex,
    reasons: BTreeMap<&'static str, String>,
    /// The semantic oracle verdict each measured request id earned. The trace
    /// cells are the **same answers** as the editor cells, so they carry the same
    /// verdict: a request whose candidate oracle failed can never appear as a
    /// verified protocol-clock sample, and a request with no oracle (an
    /// unmeasurable anchor) stays `None` and makes the cell unjudged.
    oracle: BTreeMap<String, Option<bool>>,
}

/// One measured cell's inputs, grouped so the signature stays one argument.
struct MeasureRequest<'a> {
    session: &'a mut Session,
    ctx: &'a Ctx,
    kind: Kind,
    rounds: u32,
    requests: u32,
    warmup: usize,
    resolved: &'a Option<Value>,
    id: &'a mut i32,
    join: &'a mut TraceJoin,
}

fn measure(request: MeasureRequest<'_>) -> Series {
    let MeasureRequest {
        session,
        ctx,
        kind,
        rounds,
        requests,
        warmup,
        resolved,
        id,
        join,
    } = request;
    let mut series = Series::new();
    // Warm-up: not measured, and never folded into the cell. Its ids are
    // deliberately **not** recorded, so a warm-up bracket is reported
    // unattributed instead of becoming a sample nobody evaluated.
    for _ in 0..warmup {
        *id += 1;
        let _ = session.request_timed(*id, kind.build(ctx, *id, resolved), CHILD_WAIT);
    }
    let mut consecutive_failures = 0;
    for _ in 0..rounds {
        for _ in 0..requests {
            *id += 1;
            join.index.record(id.to_string(), kind.capability());
            match session.request_timed(*id, kind.build(ctx, *id, resolved), CHILD_WAIT) {
                Ok((nanos, value)) => {
                    consecutive_failures = 0;
                    let reading = kind.oracle_reading(&value);
                    join.oracle.insert(id.to_string(), reading.verdict);
                    if let Some(reason) = reading.reason {
                        join.reasons
                            .entry(kind.capability().name())
                            .or_insert(reason);
                    }
                    series.push(Sample::answered_with_oracle(
                        micros_of_nanos(nanos),
                        reading.verdict,
                    ));
                }
                Err(_) => {
                    consecutive_failures += 1;
                    series.push(Sample::terminal(
                        arkts_lsp_test_support::interaction_slo::Terminal::Failed,
                        0,
                    ));
                    if consecutive_failures >= 3 {
                        return series;
                    }
                }
            }
        }
    }
    series
}

fn collect_frames(
    sent: &[(i32, Instant)],
    timeout: std::time::Duration,
    mut next: impl FnMut(std::time::Duration) -> Result<Message, String>,
) -> Vec<Result<(u64, lsp_server::Response), String>> {
    let ids: BTreeMap<_, _> = sent.iter().copied().collect();
    let deadline = sent
        .iter()
        .map(|(_, started)| *started)
        .min()
        .unwrap_or_else(Instant::now)
        + timeout;
    let mut frames = BTreeMap::new();
    let mut failure = "response deadline elapsed".to_owned();
    while frames.len() < ids.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match next(remaining) {
            Ok(Message::Response(frame)) => {
                if let Ok(id) = frame.id.to_string().parse::<i32>()
                    && let Some(started) = ids.get(&id)
                {
                    frames
                        .entry(id)
                        .or_insert((performance::nanos(started.elapsed()), frame));
                }
            }
            Ok(_) => {}
            Err(reason) => {
                failure = reason;
                break;
            }
        }
    }
    sent.iter()
        .map(|(id, _)| frames.remove(id).ok_or_else(|| failure.clone()))
        .collect()
}

trait ProbeSession {
    fn batch_frames(
        &mut self,
        sent: &[(i32, Instant)],
        timeout: std::time::Duration,
    ) -> Vec<Result<(u64, lsp_server::Response), String>>;
    fn send(&mut self, message: &Message) -> Result<(), String>;
    fn request_timed(
        &mut self,
        id: i32,
        message: Message,
        timeout: std::time::Duration,
    ) -> Result<(u64, Value), String>;
    fn response_frame(
        &mut self,
        id: i32,
        timeout: std::time::Duration,
    ) -> Result<lsp_server::Response, String>;
}

impl ProbeSession for Session {
    fn batch_frames(
        &mut self,
        sent: &[(i32, Instant)],
        timeout: std::time::Duration,
    ) -> Vec<Result<(u64, lsp_server::Response), String>> {
        collect_frames(sent, timeout, |wait| self.next_frame(wait))
    }

    fn send(&mut self, message: &Message) -> Result<(), String> {
        Session::send(self, message)
    }
    fn request_timed(
        &mut self,
        id: i32,
        message: Message,
        timeout: std::time::Duration,
    ) -> Result<(u64, Value), String> {
        Session::request_timed(self, id, message, timeout)
    }
    fn response_frame(
        &mut self,
        id: i32,
        timeout: std::time::Duration,
    ) -> Result<lsp_server::Response, String> {
        self.expect_response_frame(id, timeout)
    }
}

/// Client document state shared by all mutation workloads in one session.
struct DocumentDriver {
    uri: String,
    version: i32,
    text: Option<String>,
}

impl DocumentDriver {
    fn new(uri: &str) -> Self {
        Self {
            uri: uri.to_owned(),
            version: 0,
            text: None,
        }
    }

    fn advance(&mut self) -> Result<i32, String> {
        self.version = self
            .version
            .checked_add(1)
            .ok_or("document version exhausted")?;
        Ok(self.version)
    }

    fn open(&mut self, text: &str) -> Result<Message, String> {
        if self.text.is_some() {
            return Err("document is already open".to_owned());
        }
        let version = self.advance()?;
        self.text = Some(text.to_owned());
        Ok(protocol::did_open(&self.uri, version, text))
    }

    fn change(&mut self, text: &str) -> Result<Message, String> {
        let previous = self.text.as_deref().ok_or("document is closed")?;
        if previous == text {
            return Err("workload edit does not change the text".to_owned());
        }
        let version = self.advance()?;
        self.text = Some(text.to_owned());
        Ok(protocol::did_change(
            &self.uri,
            version,
            vec![lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
        ))
    }

    fn close(&mut self) -> Result<Message, String> {
        self.text.take().ok_or("document is already closed")?;
        Ok(protocol::did_close(&self.uri))
    }
}

fn prepare(session: &mut Session, ctx: &Ctx) -> Result<DocumentDriver, String> {
    let mut document = DocumentDriver::new(&ctx.page_uri);
    session.send(&document.open(PAGE)?)?;
    let id = ID_BASE - 1;
    session.request_timed(id, Kind::Hover.build(ctx, id, &None), CHILD_WAIT)?;
    Ok(document)
}

fn restore_document(
    session: &mut impl ProbeSession,
    ctx: &Ctx,
    document: &mut DocumentDriver,
) -> Result<(), String> {
    let notification = match document.text.as_deref() {
        None => Some(document.open(PAGE)?),
        Some(text) if text != PAGE => Some(document.change(PAGE)?),
        Some(_) => None,
    };
    if let Some(notification) = notification {
        session.send(&notification)?;
    }
    let id = ID_BASE + 890_000;
    let (_, value) = session.request_timed(id, Kind::Hover.build(ctx, id, &None), CHILD_WAIT)?;
    if !hover_contains(&value, "idOf") {
        return Err("restored document did not answer its hover witness".to_owned());
    }
    Ok(())
}

/// One cell from a series.
fn cell(
    collector: &mut Collector,
    kind: Kind,
    temperature: Temperature,
    clock: Clock,
    series: Series,
) {
    cell_for(collector, kind.capability(), temperature, clock, series);
}

/// One cell under an explicit capability, for the lifecycle notifications whose
/// capability is not the probe that proves they were applied.
fn cell_for(
    collector: &mut Collector,
    capability: Capability,
    temperature: Temperature,
    clock: Clock,
    series: Series,
) {
    for sample in series.samples() {
        collector.record(capability, temperature, clock, *sample);
    }
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match run(&options) {
        Ok(exit) => exit,
        Err(message) => {
            eprintln!("scale_slo_bench: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: &Options) -> Result<ExitCode, String> {
    let started = Instant::now();
    // The host is probed before the corpus is generated, so a run that claims
    // the reference machine refuses on a mismatch without doing any work.
    let host = HostFacts::probe();
    if let Some(path) = &options.record_reference_profile {
        record_reference_profile(path, &host)?;
        return Ok(ExitCode::SUCCESS);
    }
    let measured = MeasuredBinary::probe(&options.binary);
    let reference = verify_reference(options, &host, &measured)?;
    let corpus_started = Instant::now();
    let (manifest, corpus_action) = ensure_corpus(options.corpus_size, &options.corpus_root)?;
    let corpus_millis = corpus_started.elapsed().as_secs_f64() * 1_000.0;
    write_page(&options.corpus_root)?;
    std::fs::create_dir_all(&options.out).map_err(|error| error.to_string())?;
    let ctx = Ctx::new(&options.corpus_root);
    let session_env = HapxSession::new();
    install_corpus_sdk(&options.corpus_root, &session_env.sdk_root)?;
    let trace_args: Vec<String> = options
        .trace_dir
        .as_ref()
        .map(|directory| {
            vec![
                "--lsp-trace-dir".to_owned(),
                directory.display().to_string(),
            ]
        })
        .unwrap_or_default();
    let extra_args: Vec<&str> = trace_args.iter().map(String::as_str).collect();

    eprintln!(
        "corpus={} action={} lines={} files={} corpus_wall_ms={:.3}",
        manifest.size,
        corpus_action,
        manifest.loc.source_lines,
        manifest.loc.source_files,
        corpus_millis
    );

    let mut collector = Collector::new();
    let mut memory_rows = Vec::new();
    let mut memory_unavailable = vec![
        "live heap: the measured process is the server child; this harness registers the counting \
         allocator in its own process, so a child's live-byte total is unavailable rather than \
         invented"
            .to_owned(),
        "pinned/queued/running bytes: no request-level accessor exposes them on the session's host"
            .to_owned(),
    ];

    if options.workloads_only {
        let workloads = scale_workloads::run(options, &ctx, &session_env, &extra_args, &manifest);
        let identity = identity(options, &manifest, &host, &measured, reference.as_ref());
        let corpus = CorpusRef {
            label: manifest.size.clone(),
            target_lines: manifest.target_lines,
            source_lines: manifest.loc.source_lines,
            source_files: manifest.loc.source_files,
            bytes: manifest.loc.bytes,
            tree_hash: manifest.tree_hash.clone(),
            sdk_config_hash: manifest.sdk_config_hash.clone(),
            workload_page: Some(workload_page()),
        };
        let report = collector.finish(identity,Some(corpus),ReportExtras { workloads,notes:vec!["Functional workload-only run: warm matrix, fixed-machine SLOs and unmeasured server clocks remain unjudged.".to_owned()],..ReportExtras::empty() });
        write_report(&report, options, &manifest)?;
        return Ok(
            if report
                .functional
                .as_ref()
                .is_some_and(|summary| summary.passed)
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            },
        );
    }

    // ---- cold phases -----------------------------------------------------
    let mut cold_runs = Vec::new();
    let mut first_usable = Series::new();
    let mut ready = Series::new();
    let mut initialize_series = Series::new();
    for run_index in 0..options.cold {
        let mut session = match Session::start(
            &options.binary,
            &session_env,
            &options.corpus_root,
            &extra_args,
        ) {
            Ok(session) => session,
            Err(reason) => {
                eprintln!("cold run {run_index}: {reason}");
                break;
            }
        };
        let spawned = Instant::now();
        let initialize_started = Instant::now();
        if let Err(reason) = session.initialize(&options.corpus_root) {
            eprintln!("cold run {run_index}: initialize: {reason}");
            let _ = session.finish();
            continue;
        }
        initialize_series.push(Sample::answered(
            micros_of_nanos(performance::nanos(initialize_started.elapsed())),
            true,
        ));
        session.send(&protocol::did_open(&ctx.page_uri, 1, PAGE))?;
        let first = session
            .request_timed(
                ID_BASE - 2,
                Kind::Hover.build(&ctx, ID_BASE - 2, &None),
                CHILD_WAIT,
            )
            .map(|(micros, _)| micros)
            .ok();
        // T_first_usable is stamped the moment the first request answers, before
        // the diagnostics request runs; T_ready is stamped after that separate
        // request. Taking both at the end would make the two phases one
        // measurement point wearing two names.
        let first_usable_at = first.as_ref().map(|_| spawned.elapsed());
        let ready_at = session
            .request_timed(
                ID_BASE - 3,
                Kind::Diagnostics.build(&ctx, ID_BASE - 3, &None),
                CHILD_WAIT,
            )
            .map(|(micros, _)| micros)
            .ok();
        if let Some(elapsed) = first_usable_at {
            first_usable.push(Sample::answered(
                micros_of_nanos(performance::nanos(elapsed)),
                true,
            ));
            cold_runs.push(elapsed.as_millis());
        }
        if ready_at.is_some() {
            ready.push(Sample::answered(
                micros_of_nanos(performance::nanos(spawned.elapsed())),
                true,
            ));
        }
        let _ = session.finish();
    }
    cell_for(
        &mut collector,
        Capability::Initialize,
        Temperature::FirstUsable,
        Clock::EditorEndToEnd,
        initialize_series,
    );
    let cold_first = first_usable.summarize();
    let cold_ready = ready.summarize();
    let cold_phases = vec![
        ColdPhase {
            phase: "first_usable".to_owned(),
            judgement: judge_cold_phase(
                "first_usable",
                &cold_first,
                None,
                &identity(options, &manifest, &host, &measured, reference.as_ref()),
            ),
            stats: cold_first,
        },
        ColdPhase {
            phase: "ready".to_owned(),
            judgement: judge_cold_phase(
                "ready",
                &cold_ready,
                None,
                &identity(options, &manifest, &host, &measured, reference.as_ref()),
            ),
            stats: cold_ready,
        },
    ];

    if options.cold_only {
        let identity = identity(options, &manifest, &host, &measured, reference.as_ref());
        let corpus_ref = CorpusRef {
            label: manifest.size.clone(),
            target_lines: manifest.target_lines,
            source_lines: manifest.loc.source_lines,
            source_files: manifest.loc.source_files,
            bytes: manifest.loc.bytes,
            tree_hash: manifest.tree_hash.clone(),
            sdk_config_hash: manifest.sdk_config_hash.clone(),
            workload_page: Some(workload_page()),
        };
        let mut cold_deferrals = deferrals(options, &manifest);
        cold_deferrals.insert(
            0,
            "This is a cold-only run: the warm interactive matrix was not executed.".to_owned(),
        );
        let report = collector.finish(
            identity,
            Some(corpus_ref),
            ReportExtras {
                cold: cold_phases,
                workloads: scale_workloads::unavailable(
                    "cold-only run did not drive independent workloads",
                ),
                notes: notes(
                    options,
                    &manifest,
                    false,
                    0.0,
                    &cold_runs,
                    reference.as_ref(),
                ),
                deferrals: cold_deferrals,
                ..ReportExtras::empty()
            },
        );
        write_report(&report, options, &manifest)?;
        return Ok(ExitCode::SUCCESS);
    }

    // ---- the measured session -------------------------------------------
    let mut session = Session::start(
        &options.binary,
        &session_env,
        &options.corpus_root,
        &extra_args,
    )?;
    session.initialize(&options.corpus_root)?;
    let mut document = prepare(&mut session, &ctx)?;
    let ready_rss = rss_of_process(session.pid());
    let mut rss_peak = ready_rss.unwrap_or(0);

    // The request-id → capability index the debug trace is joined with. Only the
    // measured matrix and its warm-up are recorded: a bracket from another phase
    // is reported unattributed instead of being guessed into a capability.
    // One monotonically increasing id for the whole matrix: the trace join keys on
    // the id, so every measured request must have its own (a per-kind restart
    // would make two capabilities own the same id, and the join refuses that).
    let mut matrix_id = ID_BASE;
    let mut join = TraceJoin::default();

    // A resolve probe needs a real completion item.
    let resolved = completion_first_item(&mut session, &ctx);

    for kind in Kind::ALL {
        let resolve = if kind == Kind::CompletionResolve {
            resolved.clone()
        } else {
            None
        };
        // References and rename complete over the whole project and take
        // seconds per request today; the contract gives them their own budget,
        // so a small sample is recorded and the full repetition stays deferred.
        let (rounds, requests, warmup) = if matches!(kind, Kind::References | Kind::Rename) {
            if options.heavy_requests == 0 {
                continue;
            }
            (1, options.heavy_requests, 1)
        } else {
            (options.rounds, options.requests, 20)
        };
        let series = measure(MeasureRequest {
            session: &mut session,
            ctx: &ctx,
            kind,
            rounds,
            requests,
            warmup,
            resolved: &resolve,
            id: &mut matrix_id,
            join: &mut join,
        });
        eprintln!(
            "cell={} n={} p95={:?}ms",
            kind.capability().name(),
            series.len(),
            series.summarize().p95_ms
        );
        // `definition` is the method row; the same-file scenario is the row the
        // SLO judges. Both carry the same samples so the method is never absent
        // from the denominator.
        if kind == Kind::DefinitionSameFile {
            cell_for(
                &mut collector,
                Capability::Definition,
                Temperature::Hot,
                Clock::EditorEndToEnd,
                series.clone(),
            );
        }
        cell(
            &mut collector,
            kind,
            Temperature::Hot,
            Clock::EditorEndToEnd,
            series,
        );
        if let Some(rss) = rss_of_process(session.pid()) {
            rss_peak = rss_peak.max(rss);
        }
    }

    // ---- the SamplePage.ets:21 prefix sequence ------------------
    let identity = identity(options, &manifest, &host, &measured, reference.as_ref());
    let mut prefix_rows = Vec::new();
    let prefixes = measure_prefixes(&mut session, &ctx, &mut document, options.prefix_requests)?;
    for (label, edit_series, hot_series) in prefixes {
        for (temperature, series) in [
            (Temperature::EditAfter, edit_series),
            (Temperature::Hot, hot_series),
        ] {
            let stats = series.summarize();
            prefix_rows.push(PrefixRow {
                prefix: label.to_owned(),
                temperature,
                clock: Clock::EditorEndToEnd,
                stats: stats.clone(),
                judgement: judge_samples(
                    Capability::CompletionScope,
                    temperature,
                    Clock::EditorEndToEnd,
                    &stats,
                    &identity,
                ),
            });
        }
    }

    // ---- lifecycle: change, open, close ---------------------------------
    let lifecycle_samples = options.rounds.saturating_mul(options.requests).min(500);
    let change_series = measure_lifecycle(
        &mut session,
        &ctx,
        Lifecycle::Change,
        lifecycle_samples,
        &mut document,
    );
    cell_for(
        &mut collector,
        Capability::Change,
        Temperature::EditAfter,
        Clock::EditorEndToEnd,
        change_series,
    );
    let open_series = measure_lifecycle(
        &mut session,
        &ctx,
        Lifecycle::Open,
        lifecycle_samples,
        &mut document,
    );
    cell_for(
        &mut collector,
        Capability::Open,
        Temperature::Ready,
        Clock::EditorEndToEnd,
        open_series,
    );
    let close_series = measure_lifecycle(
        &mut session,
        &ctx,
        Lifecycle::Close,
        lifecycle_samples,
        &mut document,
    );
    cell_for(
        &mut collector,
        Capability::Close,
        Temperature::Ready,
        Clock::EditorEndToEnd,
        close_series,
    );

    // ---- cancel storm ----------------------------------------------------
    restore_document(&mut session, &ctx, &mut document)?;
    let cancel_series = cancel_storm(
        &mut session,
        &ctx,
        options.rounds.saturating_mul(options.requests).min(200),
    );
    cell_for(
        &mut collector,
        Capability::Cancel,
        Temperature::Hot,
        Clock::EditorEndToEnd,
        cancel_series,
    );

    let hot_rss = rss_of_process(session.pid());
    rss_peak = rss_peak.max(hot_rss.unwrap_or(0));
    let started_shutdown = Instant::now();
    let shutdown_ok = session
        .finish()
        .map(|(status, _)| status.success())
        .unwrap_or(false);
    let shutdown_ms = shutdown_started_millis(started_shutdown);
    let mut shutdown_series = Series::new();
    shutdown_series.push(Sample::answered(millis_to_micros(shutdown_ms), shutdown_ok));
    cell_for(
        &mut collector,
        Capability::Shutdown,
        Temperature::Ready,
        Clock::EditorEndToEnd,
        shutdown_series,
    );

    memory_rows.push(MemoryRow {
        phase: "ready".to_owned(),
        steady_bytes: None,
        peak_bytes: None,
        rss_bytes: ready_rss,
        pinned_bytes: None,
        queued_bytes: None,
        running_bytes: None,
        per_million_loc_bytes: None,
        per_open_file_bytes: None,
        unavailable: memory_unavailable.clone(),
    });
    memory_rows.push(MemoryRow {
        phase: "run_peak".to_owned(),
        steady_bytes: None,
        peak_bytes: None,
        rss_bytes: Some(rss_peak),
        pinned_bytes: None,
        queued_bytes: None,
        running_bytes: None,
        per_million_loc_bytes: None,
        per_open_file_bytes: None,
        unavailable: memory_unavailable.clone(),
    });
    memory_rows.push(MemoryRow {
        phase: "hot".to_owned(),
        steady_bytes: None,
        peak_bytes: None,
        rss_bytes: hot_rss,
        pinned_bytes: None,
        queued_bytes: None,
        running_bytes: None,
        per_million_loc_bytes: None,
        per_open_file_bytes: None,
        unavailable: memory_unavailable.clone(),
    });
    memory_unavailable.push(
        "per-1M-LOC and per-open-file increments: one corpus size was measured in this run; the \
         increments need two sizes on the same machine"
            .to_owned(),
    );

    // ---- reload ----------------------------------------------------------
    let mut reload_series = Series::new();
    if let Ok(mut fresh) = Session::start(
        &options.binary,
        &session_env,
        &options.corpus_root,
        &extra_args,
    ) && fresh.initialize(&options.corpus_root).is_ok()
    {
        fresh.send(&protocol::did_open(&ctx.page_uri, 1, PAGE))?;
        if let Ok((nanos, value)) = fresh.request_timed(
            ID_BASE - 4,
            Kind::DefinitionCrossFile.build(&ctx, ID_BASE - 4, &None),
            CHILD_WAIT,
        ) {
            reload_series.push(Sample::answered(
                micros_of_nanos(nanos),
                Kind::DefinitionCrossFile.oracle(&value),
            ));
        }
        let _ = fresh.finish();
    }
    cell_for(
        &mut collector,
        Capability::Reload,
        Temperature::Ready,
        Clock::EditorEndToEnd,
        reload_series,
    );

    // ---- protocol/compute clocks from a debug trace ----------------------
    //
    // The trace records the JSON-RPC **method**, and a method is not a
    // capability (five completion kinds share `textDocument/completion`, four
    // navigation kinds share `textDocument/definition`). The harness records
    // what each id it sent was for, and the join attributes each bracket to
    // exactly that capability; a bracket from a phase the matrix did not record
    // (cold, lifecycle, prefix) is reported **unattributed** with the method it
    // saw rather than guessed into a capability. Both server clocks are reported
    // per capability and stay unjudged: the 80/150 ms envelope is the editor
    // clock's, and only it is judged.
    let mut trace_summary = None;
    if let Some(trace_dir) = &options.trace_dir {
        let joined = protocol_trace::join_trace(trace_dir, &join.index);
        for capability in joined.measured() {
            let mut protocol_series = Series::new();
            let mut compute_series = Series::new();
            for (id, bracket) in joined.brackets(capability) {
                // The bracket belongs to the answer the editor cell measured, so
                // it carries that answer's oracle. `None` is an unmeasurable
                // anchor, never a pass.
                let oracle = join.oracle.get(id).copied().flatten();
                if let Some(millis) = bracket.receive_to_write_ms() {
                    protocol_series.push(Sample::answered_with_oracle(
                        millis_to_micros(millis.max(0.0)),
                        oracle,
                    ));
                }
                if let Some(millis) = bracket.compute_ms() {
                    compute_series.push(Sample::answered_with_oracle(
                        millis_to_micros(millis.max(0.0)),
                        oracle,
                    ));
                }
            }
            if !protocol_series.is_empty() {
                cell_for(
                    &mut collector,
                    capability,
                    Temperature::Hot,
                    Clock::ProtocolReceiveToWrite,
                    protocol_series,
                );
            }
            if !compute_series.is_empty() {
                cell_for(
                    &mut collector,
                    capability,
                    Temperature::Hot,
                    Clock::ServerCompute,
                    compute_series,
                );
            }
        }
        let mut unattributed_methods: BTreeMap<&str, usize> = BTreeMap::new();
        for unknown in &joined.unattributed {
            let method = unknown.method.as_deref().unwrap_or("(none)");
            *unattributed_methods.entry(method).or_default() += 1;
        }
        trace_summary = Some(format!(
            "Debug trace joined by request id: {} bracket(s) attributed to {} capability(ies); \
             {} unattributed by method {:?} (requests this matrix did not record — warm-ups, \
             cold, lifecycle and prefix requests — never guessed from the ambiguous method); \
             {} recorded id(s) absent from the trace.",
            joined.attributed_count(),
            joined.measured().count(),
            joined.unattributed.len(),
            unattributed_methods,
            joined.missing.len()
        ));
    }

    let workloads = scale_workloads::run(options, &ctx, &session_env, &extra_args, &manifest);

    // ---- the report ------------------------------------------------------
    let corpus_ref = CorpusRef {
        label: manifest.size.clone(),
        target_lines: manifest.target_lines,
        source_lines: manifest.loc.source_lines,
        source_files: manifest.loc.source_files,
        bytes: manifest.loc.bytes,
        tree_hash: manifest.tree_hash.clone(),
        sdk_config_hash: manifest.sdk_config_hash.clone(),
        workload_page: Some(workload_page()),
    };
    let mut notes = notes(
        options,
        &manifest,
        shutdown_ok,
        shutdown_ms,
        &cold_runs,
        reference.as_ref(),
    );
    for (capability, reason) in &join.reasons {
        notes.push(format!("Oracle reading for `{capability}`: {reason}"));
    }
    if let Some(summary) = &trace_summary {
        notes.push(summary.clone());
    }
    let deferrals = deferrals(options, &manifest);
    let report = collector.finish(
        identity,
        Some(corpus_ref),
        ReportExtras {
            prefix: prefix_rows,
            workloads,
            cold: cold_phases,
            memory: MemoryReport {
                rows: memory_rows,
                unavailable: memory_unavailable,
            },
            notes,
            deferrals,
        },
    );
    write_report(&report, options, &manifest)?;
    eprintln!("elapsed={:?}", started.elapsed());
    if options.fail_on_incomplete && !report.is_clean() {
        return Ok(ExitCode::FAILURE);
    }
    if options.fail_on_miss
        && report
            .cells
            .iter()
            .any(|cell| matches!(cell.judgement, Judgement::Missed { .. }))
    {
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// Write the JSON and Markdown report and print the headline table.
fn write_report(
    report: &arkts_lsp_test_support::interaction_slo::Report,
    options: &Options,
    manifest: &ScaleManifest,
) -> Result<(), String> {
    if let Err(problems) = report.validate() {
        eprintln!("report invalid:");
        for problem in problems {
            eprintln!("  {problem}");
        }
        return Err("the report contradicts itself".to_owned());
    }
    let report_path = options
        .out
        .join(format!("scale-slo-{}.json", manifest.size));
    std::fs::write(
        &report_path,
        report.json().map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let markdown_path = options.out.join(format!("scale-slo-{}.md", manifest.size));
    std::fs::write(&markdown_path, report.to_markdown()).map_err(|error| error.to_string())?;
    println!("report={}", report_path.display());
    println!("markdown={}", markdown_path.display());
    if options.workloads_only {
        let summary = report
            .functional
            .as_ref()
            .ok_or("functional report summary missing")?;
        println!(
            "functional_summary passed={} applicable={} skipped={:?} reasons={:?}",
            summary.passed, summary.applicable, summary.skipped, summary.reasons
        );
        println!(
            "slo_summary verdict={} clean={} matrix=not_executed; SLO incompleteness is independent of functional exit",
            report.verdict.name(),
            report.is_clean()
        );
        return Ok(());
    }

    for row in &report.cells {
        println!(
            "cell capability={} temperature={} clock={} n={} p50={:?} p95={:?} p99={:?} max={:?} \
             ge80={} ge150={} verdict={:?}",
            row.capability.name(),
            row.temperature.name(),
            row.clock.name(),
            row.stats.count,
            row.stats.p50_ms,
            row.stats.p95_ms,
            row.stats.p99_ms,
            row.stats.max_ms,
            row.stats.at_or_above_80ms,
            row.stats.at_or_above_150ms,
            row.judgement
        );
        if let Some(retention) = &row.samples {
            println!(
                "retained capability={} temperature={} clock={} matched={} retained={} \
                 truncated={} reasons={:?}",
                row.capability.name(),
                row.temperature.name(),
                row.clock.name(),
                retention.matched,
                retention.retained,
                retention.truncated,
                retention.reasons
            );
        }
    }
    println!(
        "summary clean={} verdict={} reasons={} frozen={} capabilities={} cells={}",
        report.is_clean(),
        report.verdict.name(),
        report.incomplete_reasons.len(),
        report.identity.is_frozen(),
        report.capabilities.len(),
        report.cells.len()
    );
    for reason in &report.incomplete_reasons {
        println!("incomplete: {reason}");
    }
    Ok(())
}

fn shutdown_started_millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

/// `Session::request_timed` reports nanoseconds; a sample stores microseconds.
fn micros_of_nanos(nanos: u64) -> u64 {
    nanos / 1_000
}

fn millis_to_micros(millis: f64) -> u64 {
    if millis <= 0.0 {
        return 0;
    }
    u64::try_from((millis * 1_000.0).round() as u128).unwrap_or(u64::MAX)
}

fn prefix_oracle(value: &Value, marker: &str) -> bool {
    let labels = completion_labels(value);
    labels.iter().any(|label| label == "SampleRecord") && labels.iter().any(|label| label == marker)
}

fn measure_prefixes(
    session: &mut impl ProbeSession,
    ctx: &Ctx,
    document: &mut DocumentDriver,
    repeats: u32,
) -> Result<Vec<(&'static str, Series, Series)>, String> {
    let mut prefixes: Vec<_> = ["S", "Sa", "Sam", "Samp", "SampleRecord"]
        .into_iter()
        .map(|prefix| (prefix, Series::new(), Series::new()))
        .collect();
    let mut prefix_id = ID_BASE + 500_000;
    'prefixes: for _ in 0..repeats {
        for (typed, edit_series, hot_series) in &mut prefixes {
            let marker = format!(
                "{typed}ZqEditVersion{}",
                document
                    .version
                    .checked_add(1)
                    .ok_or("document version exhausted")?
            );
            let edited = prefix_document(typed, &marker);
            let change = document.change(&edited)?;
            let column = PREFIX_COLUMN + u32::try_from(typed.encode_utf16().count()).unwrap_or(0);
            if session.send(&change).is_err() {
                edit_series.push(Sample::terminal(
                    arkts_lsp_test_support::interaction_slo::Terminal::Failed,
                    0,
                ));
                break 'prefixes;
            }
            for series in [edit_series, hot_series] {
                prefix_id += 1;
                let started = Instant::now();
                let sample = match session.request_timed(
                    prefix_id,
                    completion_at(ctx, prefix_id, PREFIX_LINE, column),
                    CHILD_WAIT,
                ) {
                    Ok((nanos, value)) => {
                        Sample::answered(micros_of_nanos(nanos), prefix_oracle(&value, &marker))
                    }
                    Err(_) => Sample::terminal(
                        arkts_lsp_test_support::interaction_slo::Terminal::Failed,
                        micros_of_nanos(performance::nanos(started.elapsed())),
                    ),
                };
                series.push(sample);
            }
        }
    }
    Ok(prefixes)
}

fn prefix_document(typed: &str, marker: &str) -> String {
    let source = replace_prefix_line(PAGE, typed);
    let declaration = "    const status: SampleStatus = this.record.status;";
    source.replacen(
        declaration,
        &format!("{declaration} const {marker}: number = 1;"),
        1,
    )
}

/// Replace the line-21 `Sam` prefix with `typed`.
fn replace_prefix_line(text: &str, typed: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if let Some(line) = lines.get_mut(PREFIX_LINE as usize) {
        *line = format!("  {typed}");
    }
    let mut joined = lines.join("\n");
    joined.push('\n');
    joined
}

/// The first completion item, for the resolve probe.
fn completion_first_item(session: &mut Session, ctx: &Ctx) -> Option<Value> {
    let id = ID_BASE + 700_000;
    let (_, value) = session
        .request_timed(id, Kind::CompletionScope.build(ctx, id, &None), CHILD_WAIT)
        .ok()?;
    match &value {
        Value::Array(items) => items.first().cloned(),
        Value::Object(_) => value
            .get("items")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .cloned(),
        _ => None,
    }
}

/// The lifecycle notification a lifecycle cell drives.
#[derive(Debug, Clone, Copy)]
enum Lifecycle {
    Change,
    Open,
    Close,
}

/// Time a notification through the response that witnesses its effect.
fn measure_lifecycle(
    session: &mut impl ProbeSession,
    ctx: &Ctx,
    lifecycle: Lifecycle,
    total: u32,
    document: &mut DocumentDriver,
) -> Series {
    let mut series = Series::new();
    let mut id = ID_BASE
        + match lifecycle {
            Lifecycle::Change => 810_000,
            Lifecycle::Open => 820_000,
            Lifecycle::Close => 830_000,
        };
    for _ in 0..total {
        let attempt = (|| -> Result<(u64, bool), String> {
            match lifecycle {
                Lifecycle::Open if document.text.is_some() => session.send(&document.close()?)?,
                Lifecycle::Change if document.text.is_none() => {
                    session.send(&document.open(PAGE)?)?
                }
                _ => {}
            }
            let marker = format!(
                "ZqLifecycleVersion{}",
                document
                    .version
                    .checked_add(1)
                    .ok_or("document version exhausted")?
            );
            let text = format!("{PAGE}\nexport const {marker}: number = 1;\n");
            let (line, character) = position_in(&text, &marker, 0, 0);
            let probe = |request_id| {
                protocol::hover_request(request_id, &ctx.page_uri, lsp_position(line, character))
            };
            if matches!(lifecycle, Lifecycle::Close) {
                let prepare = if document.text.is_some() {
                    document.change(&text)?
                } else {
                    document.open(&text)?
                };
                session.send(&prepare)?;
                id += 1;
                let (_, before) = session.request_timed(id, probe(id), CHILD_WAIT)?;
                if !hover_contains(&before, &marker) {
                    return Err("close precondition did not publish its overlay marker".to_owned());
                }
            }
            let notification = match lifecycle {
                Lifecycle::Change => document.change(&text)?,
                Lifecycle::Open => document.open(&text)?,
                Lifecycle::Close => document.close()?,
            };
            let started = Instant::now();
            session.send(&notification)?;
            id += 1;
            let (_, value) = session.request_timed(id, probe(id), CHILD_WAIT)?;
            let micros = micros_of_nanos(performance::nanos(started.elapsed()));
            let oracle = if matches!(lifecycle, Lifecycle::Close) {
                value.is_null()
            } else {
                hover_contains(&value, &marker)
            };
            Ok((micros, oracle))
        })();
        match attempt {
            Ok((micros, oracle)) => series.push(Sample::answered(micros, oracle)),
            Err(_) => {
                series.push(Sample::terminal(
                    arkts_lsp_test_support::interaction_slo::Terminal::Failed,
                    0,
                ));
                break;
            }
        }
    }
    series
}

fn cancel_sample(response: Result<lsp_server::Response, String>, micros: u64) -> Sample {
    use arkts_lsp_test_support::interaction_slo::Terminal;
    match response {
        Ok(response) => match response.response_result {
            Ok(value) => Sample::answered(micros, Kind::Hover.oracle(&value)),
            Err(error) if error.code == lsp_server::ErrorCode::RequestCanceled as i32 => {
                Sample::terminal(Terminal::Cancelled, micros)
            }
            Err(_) => Sample::terminal(Terminal::Failed, micros),
        },
        Err(_) => Sample::terminal(Terminal::Failed, micros),
    }
}

/// Every attempted probe keeps its observed terminal state, including races
/// that answer before cancellation and failures that never observe a response.
fn cancel_storm(session: &mut impl ProbeSession, ctx: &Ctx, total: u32) -> Series {
    use arkts_lsp_test_support::interaction_slo::Terminal;
    let mut series = Series::new();
    let mut id = ID_BASE + 600_000;
    for _ in 0..total {
        id += 1;
        let message = Kind::Hover.build(ctx, id, &None);
        let started = Instant::now();
        if session
            .send(&message)
            .and_then(|()| session.send(&protocol::cancel_request(id)))
            .is_err()
        {
            series.push(Sample::terminal(
                Terminal::Failed,
                micros_of_nanos(performance::nanos(started.elapsed())),
            ));
            break;
        }
        let response = session.response_frame(id, CHILD_WAIT);
        series.push(cancel_sample(
            response,
            micros_of_nanos(performance::nanos(started.elapsed())),
        ));
    }
    series
}

/// Load the declared profile and check it against the live host, or explain
/// every mismatch and refuse. `--reference-machine` is never trusted on its own.
fn verify_reference(
    options: &Options,
    host: &HostFacts,
    measured: &MeasuredBinary,
) -> Result<Option<VerifiedProfile>, String> {
    if !options.reference_machine {
        return Ok(None);
    }
    let path = options.reference_profile.as_ref().ok_or_else(|| {
        "a reference run requires --reference-profile PATH; no developer-machine profile is \
         committed to the repository"
            .to_owned()
    })?;
    let profile = MachineProfile::load(path)?;
    match profile.verify(host, measured, CACHE_INDEX_MODE, SDK_CONFIG_MODE) {
        Ok(verified) => {
            eprintln!(
                "reference_profile={} path={} verified against the live host (harness build \
                 profile {}, measured binary build profile {})",
                verified.id,
                path.display(),
                verified.build_profile,
                verified.binary_profile
            );
            for warning in &verified.warnings {
                eprintln!("reference_profile warning: {warning}");
            }
            Ok(Some(verified))
        }
        Err(problems) => Err(format!(
            "the reference-machine declaration {} does not match this host or the measured binary, so no SLO verdict \
             is claimed:\n  - {}\nDeclare this machine explicitly with \
             `--record-reference-profile PATH`, review and commit the file, then pass \
             `--reference-profile PATH`; there is no silent fallback.",
            path.display(),
            problems.join("\n  - ")
        )),
    }
}

/// Write the live host's declaration to `path` and stop. The file is written
/// `UNREVIEWED`, so it cannot verify until a person reviews the power/thermal
/// note and the concurrency policy and commits it.
fn record_reference_profile(path: &Path, host: &HostFacts) -> Result<(), String> {
    if path.exists() {
        return Err(format!(
            "refusing to overwrite the existing profile {}; delete it explicitly or choose another \
             --record-reference-profile path",
            path.display()
        ));
    }
    let profile = MachineProfile::recorded(host);
    let text = profile.to_toml().map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(path, text).map_err(|error| error.to_string())?;
    println!("recorded_reference_profile={}", path.display());
    println!(
        "Review the machine/concurrency/power notes and replace `declared_by`, then commit the \
         file and rerun with `--reference-machine --reference-profile {}`.",
        path.display()
    );
    Ok(())
}

/// The harness checkout's state at measurement time.
///
/// The measurement is made from a working tree, not from a release tarball, so
/// `release_sha` alone is not an identity: the harness code that produced the
/// numbers may be uncommitted. The dirty flag is recorded beside the SHA and
/// ignored under `target/` (build output is not harness source).
fn worktree_state() -> (Option<String>, &'static str) {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(manifest_dir)
        .args(["status", "--porcelain"])
        .output();
    let dirty = output.ok().is_some_and(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| !line.trim().is_empty() && !line.contains("target/"))
    });
    (
        performance::harness_commit(),
        if dirty { "dirty" } else { "clean" },
    )
}

fn identity(
    options: &Options,
    manifest: &ScaleManifest,
    host: &HostFacts,
    measured: &MeasuredBinary,
    reference: Option<&VerifiedProfile>,
) -> Identity {
    let (release_sha, worktree) = worktree_state();
    let version = measured
        .version_line
        .clone()
        .unwrap_or_else(|| "hapx (version unavailable)".to_owned());
    let server_build_profile = measured
        .profile
        .clone()
        .unwrap_or_else(|| "unreported".to_owned());
    // Both profiles are named: the harness that produced the numbers and the
    // server binary it measured. A reference run has already refused if the
    // binary did not state one or it disagreed with the profile.
    let build_identity = Some(format!(
        "{version}; harness HEAD {}; worktree {worktree}; harness build profile {}; measured \
         binary build profile {server_build_profile}",
        release_sha.as_deref().unwrap_or("unknown"),
        host.build_profile
    ));
    Identity {
        release_sha,
        build_identity,
        sdk_config_hash: Some(workload_hash(&format!(
            "{}:{}",
            manifest.sdk_config_hash,
            sdk_overlay_hash()
        ))),
        os: Some(host.os.clone()),
        arch: Some(host.arch.clone()),
        memory_bytes: host
            .memory_bytes
            .or_else(performance::physical_memory_bytes),
        cpus: host.cpus.or_else(|| {
            std::thread::available_parallelism()
                .ok()
                .map(|cpus| cpus.get())
        }),
        machine: host.model.as_ref().map(|model| match &host.cpu {
            Some(cpu) => format!("{model} / {cpu}"),
            None => model.clone(),
        }),
        build_profile: Some(host.build_profile.clone()),
        server_build_profile: measured.profile.clone(),
        // A reference run is true only after `verify_reference` checked the
        // committed profile field by field against this host and this binary.
        reference_machine: reference.is_some(),
        reference_profile: reference.map(|verified| {
            format!(
                "{} declared by {} at {}",
                verified.id, verified.declared_by, verified.declared_at
            )
        }),
        power: reference.map(|verified| verified.power.clone()),
        cpu_concurrency: reference.map(|verified| verified.cpu_concurrency.clone()),
        editor: reference.map(|verified| verified.editor.clone()),
        cache_index_mode: Some(CACHE_INDEX_MODE.to_owned()),
        workload_version: Some(format!(
            "{}/{}+page/{}+sdk/{}+workloads/v1-wide4097-multi6-mixed8-churn32x{}",
            manifest.size,
            manifest.tree_hash,
            page_overlay_hash(),
            sdk_overlay_hash(),
            options.pressure_declarations
        )),
        repeats: Repeats {
            hot_rounds: options.rounds,
            requests_per_round: options.requests,
            cold_runs: options.cold,
        },
        budgets: Budgets::CONTRACT,
    }
}

fn notes(
    options: &Options,
    manifest: &ScaleManifest,
    shutdown_ok: bool,
    shutdown_ms: f64,
    cold_wall: &[u128],
    reference: Option<&VerifiedProfile>,
) -> Vec<String> {
    let mut notes = vec![
        format!(
            "Workload overlays: page hash {}, SDK hash {}, SDK files {:?}. Identity.sdk_config_hash hashes the generator SDK/config hash {} plus the SDK overlay hash; CorpusRef retains the unchanged generator manifest identity.",
            page_overlay_hash(), sdk_overlay_hash(), sdk_overlay_files().map(|(path, _)| path).collect::<Vec<_>>(), manifest.sdk_config_hash
        ),
        format!(
            "The corpus is synthetic and versioned: {} lines by {}, tree {}, seed {}. It is a \
             workload, not a claim about a real application.",
            manifest.loc.source_lines, manifest.loc.algorithm, manifest.tree_hash, manifest.seed
        ),
        format!(
            "The SamplePage.ets:21 sequence drives a hermetic stand-in at {PAGE_RELATIVE} \
             whose line 21 is exactly `  Sam`."
        ),
        format!(
            "Cold start: {} runs; wall time per run {:?} ms. T_first_usable is the first answered \
             request after initialize, T_ready the first answered pull diagnostic.",
            cold_wall.len(),
            cold_wall.to_vec()
        ),
        format!(
            "Shutdown: exit success={shutdown_ok}, shutdown+exit wall {shutdown_ms:.3} ms over one \
             run."
        ),
        "The 80/150 ms envelope is judged only on the editor end-to-end clock, only for warm \
         interactive cells, only with a semantic oracle and only when the header is frozen."
            .to_owned(),
        "Formatting is not driven by this harness (it has no formatting probe), although the \
         server serves textDocument/formatting (). It stays in the denominator as the \
         one undriven row (Capability::driven)."
            .to_owned(),
        "Resource completion is driven by the `$rawfile('assets/lo|')` anchor over a real \
         `resources/rawfile/assets/logo.txt` fixture; the corpus's hermetic SDK stub is installed \
         into the session's registered toolchain, so SDK navigation is driven too."
            .to_owned(),
        "ArkUI attribute completion requires fontSize from the shared hermetic TextAttribute declaration; inherited CommonMethod members are covered by the protocol regression. This synthetic SDK does not establish real-SDK ArkUI timing (/)."
            .to_owned(),
        format!(
            "Repeat policy actually run: {} rounds × {} requests per interactive warm cell, {} \
             cold runs, {} requests per prefix cell, and {} samples for references/rename (their \
             full-completion budget is pending).",
            options.rounds, options.requests, options.cold, options.prefix_requests,
            options.heavy_requests
        ),
    ];
    if let Some(reference) = reference {
        notes.push(format!(
            "Reference machine: profile `{}` declared by {} at {}, verified against the live host \
             (model/CPU, OS version, arch, RAM, CPUs, power supply, harness build profile, cache \
             mode and SDK mode) and against the measured binary's own `--version` build profile \
             ({}: {}). The harness is a protocol client: it measures the client round-trip, not \
             editor trigger/debounce/presentation; real UI timing is /.",
            reference.id,
            reference.declared_by,
            reference.declared_at,
            reference.binary_profile,
            reference.binary_version
        ));
        for warning in &reference.warnings {
            notes.push(format!("Reference profile warning: {warning}"));
        }
    } else {
        notes.push(
            "This is not a verified reference run (--reference-machine was not passed or its \
             profile was not loaded): every judged cell stays unjudged and no wall-clock SLO \
             verdict is claimed. The header records the machine instead."
                .to_owned(),
        );
    }
    notes
}

fn deferrals(options: &Options, manifest: &ScaleManifest) -> Vec<String> {
    let mut deferrals = vec![
        format!(
            "The interactive warm cells ({} capabilities are judged by the 80/150 envelope) still \
             need the frozen 5 × 1000 repetition on the fixed reference machine before their \
             P95/P99 can be called met or missed.",
            Capability::ALL
                .iter()
                .filter(|capability| capability.judged_by_interactive_slo())
                .count()
        ),
        "The cold budgets (T_first_usable, T_ready) and the memory ceilings are not frozen yet; \
         cold cells are reported and left unjudged."
            .to_owned(),
        "Per-1M-LOC and per-open-file memory increments need a second and third corpus size \
         measured on the same machine."
            .to_owned(),
        "The deterministic work gate covers lock waits (ParseCache::lock_waits through \
         AnalysisSnapshot::parse_cache) and task boundaries (TaskPool::task_boundaries, accepted \
         spawns) as of this round; they still are not wall-clock readings."
            .to_owned(),
    ];
    if manifest.size != "10m" {
        deferrals.push(format!(
            "This run measured `{}`; the 10M-line acceptance needs the same harness at 10m within \
             the time box.",
            manifest.size
        ));
    }
    if options.trace_dir.is_none() {
        deferrals.push(
            "The server receive→write and compute clocks need a debug binary with --lsp-trace-dir; \
             this release run reports them unavailable."
                .to_owned(),
        );
    }
    deferrals
}

#[cfg(test)]
mod workload_tests {
    use super::*;
    use arkts_lsp::features::completion::completion;
    use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
    use arkts_lsp_test_support::snapshot::{empty_project, snapshot_for};

    #[test]
    fn member_probe_targets_the_bare_receiver_and_requires_real_members() {
        let ctx = Ctx::new(Path::new("/workload"));
        let (line, character) = ctx.at("member");
        let source_line = PAGE.lines().nth(line as usize).expect("member line");
        assert_eq!(source_line, "    this.record.");
        assert_eq!(character as usize, source_line.encode_utf16().count());
        let snapshot = snapshot_for(empty_project("member-workload-probe"), &ctx.page_uri, PAGE);
        let result = completion(&snapshot, &ctx.page_uri, lsp_position(line, character));
        let labels: Vec<_> = result
            .into_iter()
            .map(|item| item.filter_text.unwrap_or(item.label))
            .collect();
        for label in ["id", "status", "kind", "idOf"] {
            assert!(labels.iter().any(|actual| actual == label), "{labels:?}");
        }
        assert!(
            Kind::CompletionMember
                .candidate_oracle()
                .unwrap()
                .judge(&labels, true)
                .is_pass()
        );
    }

    pub(super) struct WireSession<'a> {
        connection: &'a lsp_server::Connection,
        pub(super) sent: Vec<Message>,
        drop_method: Option<&'static str>,
        stale_changes: bool,
        pub(super) fail_requests: bool,
    }

    impl ProbeSession for WireSession<'_> {
        fn batch_frames(
            &mut self,
            sent: &[(i32, Instant)],
            timeout: std::time::Duration,
        ) -> Vec<Result<(u64, lsp_server::Response), String>> {
            if self.fail_requests {
                return sent
                    .iter()
                    .map(|_| Err("injected batch failure".to_owned()))
                    .collect();
            }
            collect_frames(sent, timeout, |wait| {
                self.connection
                    .receiver
                    .recv_timeout(wait)
                    .map_err(|error| error.to_string())
            })
        }

        fn send(&mut self, message: &Message) -> Result<(), String> {
            self.sent.push(message.clone());
            if matches!(message, Message::Notification(n) if Some(n.method.as_str()) == self.drop_method)
            {
                return Ok(());
            }
            let mut message = message.clone();
            if self.stale_changes
                && let Message::Notification(notification) = &mut message
                && notification.method == "textDocument/didChange"
            {
                notification.params["textDocument"]["version"] = json!(1);
            }
            self.connection
                .sender
                .send(message)
                .map_err(|error| error.to_string())
        }
        fn request_timed(
            &mut self,
            id: i32,
            message: Message,
            _timeout: std::time::Duration,
        ) -> Result<(u64, Value), String> {
            if self.fail_requests {
                return Err("injected request failure".to_owned());
            }
            let started = Instant::now();
            self.send(&message)?;
            let value = protocol::receive_response(self.connection, id)
                .response_result
                .map_err(|error| format!("{error:?}"))?;
            Ok((performance::nanos(started.elapsed()), value))
        }
        fn response_frame(
            &mut self,
            id: i32,
            _timeout: std::time::Duration,
        ) -> Result<lsp_server::Response, String> {
            if self.fail_requests {
                return Err("injected response failure".to_owned());
            }
            Ok(protocol::receive_response(self.connection, id))
        }
    }

    pub(super) fn with_protocol<T>(
        with_arkui: bool,
        run: impl FnOnce(&mut WireSession<'_>, &Ctx) -> T,
    ) -> T {
        with_protocol_fixture(with_arkui, |_, _| {}, |wire, ctx, _, _| run(wire, ctx))
    }

    pub(super) fn with_protocol_fixture<T>(
        with_arkui: bool,
        setup: impl FnOnce(
            &arkts_lsp_test_support::sdk_fixture::Materialized,
            &arkts_lsp::base_db::MemLoaderIo,
        ),
        run: impl FnOnce(
            &mut WireSession<'_>,
            &Ctx,
            &arkts_lsp_test_support::sdk_fixture::Materialized,
            &arkts_lsp::base_db::MemLoaderIo,
        ) -> T,
    ) -> T {
        let mut sdk = SdkFixture::new()
            .project_file(PAGE_REL, PAGE)
            .project_file("entry/src/main/ets/pages/SampleModel.ets", MODEL)
            .project_file("entry/src/main/ets/pages/SampleCategory.ets", KIND);
        for (path, text) in sdk_overlay_files() {
            if with_arkui || !path.contains("/component/") {
                sdk = sdk.sdk_file(path.strip_prefix("sdk/").unwrap(), text);
            }
        }
        let fixture = sdk.materialize().expect("workload fixture");
        let mut ctx = Ctx::new(&fixture.project_root);
        ctx.page_path = fixture.page_path();
        ctx.page_uri = path_to_uri(&ctx.page_path);
        let config = arkts_lsp::ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let io = fixture.mem_io();
        setup(&fixture, &io);
        let (connection, handle) = protocol::spawn_server_with_io(config, io.clone());
        connection
            .sender
            .send(protocol::initialize_request(&fixture.project_root))
            .unwrap();
        protocol::receive_response(&connection, protocol::INITIALIZE_ID);
        connection.sender.send(protocol::initialized()).unwrap();
        let passed = protocol::await_preload(&connection);
        protocol::await_sdk_warmup(&connection, &passed);
        let mut wire = WireSession {
            connection: &connection,
            sent: Vec::new(),
            drop_method: None,
            stale_changes: false,
            fail_requests: false,
        };
        let result = run(&mut wire, &ctx, &fixture, &io);
        protocol::shutdown_session(&connection);
        handle
            .join()
            .expect("server thread")
            .expect("server shutdown");
        result
    }

    fn protocol_answers(with_arkui: bool) -> (Value, Value) {
        with_protocol(with_arkui, |wire, ctx| {
            let mut document = DocumentDriver::new(&ctx.page_uri);
            wire.send(&document.open(PAGE).unwrap()).unwrap();
            let (_, member) = wire
                .request_timed(10, Kind::CompletionMember.build(ctx, 10, &None), CHILD_WAIT)
                .unwrap();
            let (_, arkui) = wire
                .request_timed(11, Kind::CompletionArkUi.build(ctx, 11, &None), CHILD_WAIT)
                .unwrap();
            (member, arkui)
        })
    }

    #[test]
    fn workload_member_and_arkui_oracles_run_through_the_protocol() {
        let (member, arkui) = protocol_answers(true);
        assert_eq!(
            Kind::CompletionMember.oracle_reading(&member).verdict,
            Some(true),
            "{member}"
        );
        assert_eq!(
            Kind::CompletionArkUi.oracle_reading(&arkui).verdict,
            Some(true),
            "{arkui}"
        );
        for label in ["fontSize", "width", "height", "id"] {
            assert!(
                completion_labels(&arkui)
                    .iter()
                    .any(|actual| actual == label),
                "{arkui}"
            );
        }
        let (_, missing) = protocol_answers(false);
        assert_eq!(
            Kind::CompletionArkUi.oracle_reading(&missing).verdict,
            Some(false),
            "{missing}"
        );
    }

    #[test]
    fn mutation_samples_use_real_edits_and_paired_lifecycle_notifications() {
        let (prefixes, prefix_messages, lifecycle_stats, messages) =
            with_protocol(true, |wire, ctx| {
                let mut document = DocumentDriver::new(&ctx.page_uri);
                wire.send(&document.open(PAGE).unwrap()).unwrap();
                let prefixes = measure_prefixes(wire, ctx, &mut document, 2)
                    .unwrap()
                    .into_iter()
                    .map(|(_, edit, hot)| (edit.summarize(), hot.summarize()))
                    .collect::<Vec<_>>();
                let prefix_messages = wire.sent.clone();
                let stats = [Lifecycle::Change, Lifecycle::Open, Lifecycle::Close]
                    .map(|kind| measure_lifecycle(wire, ctx, kind, 2, &mut document).summarize());
                restore_document(wire, ctx, &mut document).unwrap();
                wire.send(&document.close().unwrap()).unwrap();
                (prefixes, prefix_messages, stats, wire.sent.clone())
            });
        for (edit, hot) in prefixes {
            for stats in [edit, hot] {
                assert_eq!((stats.count, stats.oracle_passed, stats.failed), (2, 2, 0));
            }
        }
        assert_eq!(prefix_messages.len(), 31);
        for group in prefix_messages[1..].chunks_exact(3) {
            assert!(
                matches!(&group[0], Message::Notification(n) if n.method == "textDocument/didChange")
            );
            for message in &group[1..] {
                assert!(
                    matches!(message, Message::Request(r) if r.method == "textDocument/completion")
                );
            }
        }
        for stats in lifecycle_stats {
            assert_eq!((stats.count, stats.oracle_passed, stats.failed), (2, 2, 0));
        }
        let mut opened = false;
        let mut previous_version = 0;
        let mut previous_text = None;
        for message in messages {
            let Message::Notification(notification) = message else {
                continue;
            };
            match notification.method.as_str() {
                "textDocument/didOpen" | "textDocument/didChange" => {
                    let version = notification.params["textDocument"]["version"]
                        .as_i64()
                        .unwrap();
                    assert!(version > previous_version);
                    previous_version = version;
                    let text = if notification.method == "textDocument/didOpen" {
                        assert!(!opened);
                        opened = true;
                        notification.params["textDocument"]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    } else {
                        assert!(opened);
                        let text = notification.params["contentChanges"][0]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned();
                        assert_ne!(previous_text.as_ref(), Some(&text));
                        text
                    };
                    previous_text = Some(text);
                }
                "textDocument/didClose" => {
                    assert!(opened);
                    opened = false;
                    previous_text = None;
                }
                _ => {}
            }
        }
        assert!(!opened);
    }

    #[test]
    fn a_prefix_marker_cannot_replace_the_sample_candidate() {
        let marker = "SamZqEditVersion2";
        let answer = |labels: &[&str]| json!({"isIncomplete":false, "items":labels.iter().map(|label| json!({"label":label})).collect::<Vec<_>>()});
        assert!(prefix_oracle(&answer(&["SampleRecord", marker]), marker));
        for labels in [
            &[marker][..],
            &["SampleRecord"][..],
            &["SamplePage", marker][..],
            &[][..],
        ] {
            assert!(!prefix_oracle(&answer(labels), marker), "{labels:?}");
        }
    }

    #[test]
    fn rejected_prefix_edits_and_request_errors_remain_failed_evidence() {
        for stale in [true, false] {
            let stats = with_protocol(true, |wire, ctx| {
                let mut document = DocumentDriver::new(&ctx.page_uri);
                wire.send(&document.open(PAGE).unwrap()).unwrap();
                wire.stale_changes = stale;
                wire.fail_requests = !stale;
                measure_prefixes(wire, ctx, &mut document, 1)
                    .unwrap()
                    .into_iter()
                    .map(|(_, edit, hot)| (edit.summarize(), hot.summarize()))
                    .collect::<Vec<_>>()
            });
            for (edit, hot) in stats {
                for reading in [edit, hot] {
                    assert_eq!(reading.count, 1);
                    assert_eq!(reading.oracle_passed, 0);
                    assert_eq!(reading.failed, u64::from(!stale));
                }
            }
        }
    }

    #[test]
    fn lifecycle_oracles_detect_dropped_notifications() {
        for (kind, method) in [
            (Lifecycle::Change, "textDocument/didChange"),
            (Lifecycle::Open, "textDocument/didOpen"),
            (Lifecycle::Close, "textDocument/didClose"),
        ] {
            let stats = with_protocol(true, |wire, ctx| {
                let mut document = DocumentDriver::new(&ctx.page_uri);
                wire.send(&document.open(PAGE).unwrap()).unwrap();
                wire.drop_method = Some(method);
                measure_lifecycle(wire, ctx, kind, 1, &mut document).summarize()
            });
            assert_eq!(
                (stats.count, stats.oracle_checked, stats.oracle_passed),
                (1, 1, 0)
            );
        }
    }

    #[test]
    fn prefix_witnesses_preserve_semantics_and_refresh_export_positions() {
        use arkts_lsp::base_db::MemLoaderIo;
        use arkts_lsp::project::SdkVersions;
        use arkts_lsp::text::Document;
        use arkts_lsp_test_support::snapshot::{preloaded_host, single_module_project};
        use std::sync::Arc;
        let root = Path::new("/workload");
        let ctx = Ctx::new(root);
        let source_root = root.join("modules/feature_01/src/main/ets");
        let project = single_module_project(
            root,
            &source_root,
            &[],
            SdkVersions::default(),
            "prefix-body-only",
        );
        let io = Arc::new(MemLoaderIo::new());
        for (relative, text) in [
            (PAGE_RELATIVE, PAGE),
            (MODEL_RELATIVE, MODEL),
            (KIND_RELATIVE, KIND),
        ] {
            io.add_file(root.join(relative), text);
        }
        let mut host = preloaded_host(project, io);
        host.open(Document::new(&ctx.page_uri, 1, PAGE));
        host.snapshot().import_catalog();
        let before = host.surface_counters();
        assert_eq!(before.catalog_builds, 1);
        for (version, typed) in (2..).zip(["S", "Sa", "Sam", "Samp", "SampleRecord"]) {
            let text = prefix_document(typed, &format!("{typed}ZqEditVersion{version}"));
            host.change(
                &ctx.page_uri,
                version,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.clone(),
                }],
            )
            .unwrap();
            let catalog = host.snapshot().import_catalog();
            let module = catalog
                .modules()
                .iter()
                .find(|module| module.target == ctx.page_path)
                .unwrap();
            let export = module
                .exports
                .iter()
                .find(|export| export.exported_name == "summarize")
                .unwrap();
            let range = export.declaration.name_range;
            assert_eq!(
                &text[u32::from(range.start()) as usize..u32::from(range.end()) as usize],
                "summarize"
            );
        }
        let after = host.surface_counters();
        assert_eq!(after.catalog_builds, before.catalog_builds);
        assert_eq!(
            after.module_surface_assemblies - before.module_surface_assemblies,
            5
        );
        assert_eq!(
            after.position_only_assemblies - before.position_only_assemblies,
            5
        );
        assert_eq!(after.sdk_surface_assemblies, before.sdk_surface_assemblies);
    }

    #[test]
    fn cancel_samples_preserve_protocol_terminals_and_microseconds() {
        use arkts_lsp_test_support::interaction_slo::Terminal;
        use lsp_server::{ErrorCode, Response};
        let cancelled = cancel_sample(
            Ok(Response::new_err(
                1.into(),
                ErrorCode::RequestCanceled as i32,
                "cancelled".to_owned(),
            )),
            micros_of_nanos(12_345),
        );
        assert_eq!(
            (cancelled.terminal, cancelled.micros, cancelled.oracle),
            (Terminal::Cancelled, 12, None)
        );
        for response in [
            Ok(Response::new_err(
                1.into(),
                ErrorCode::InternalError as i32,
                "failed".to_owned(),
            )),
            Err("timeout".to_owned()),
        ] {
            assert_eq!(cancel_sample(response, 12).terminal, Terminal::Failed);
        }
        let answered = cancel_sample(
            Ok(Response::new_ok(1.into(), json!({"contents":"idOf"}))),
            12,
        );
        assert_eq!(
            (answered.terminal, answered.oracle),
            (Terminal::Answered, Some(true))
        );
        assert_eq!(
            cancel_sample(Ok(Response::new_ok(1.into(), Value::Null)), 12).oracle,
            Some(false)
        );
    }

    #[test]
    fn hover_oracles_reject_empty_or_unrelated_success_payloads() {
        use arkts_lsp_test_support::interaction_slo::Terminal;
        use lsp_server::Response;
        for value in [
            Value::Null,
            json!({}),
            json!([]),
            json!({"contents":""}),
            json!({"contents":[]}),
            json!({"contents":{"kind":"markdown","value":""}}),
            json!({"idOf":"not hover contents"}),
            json!({"contents":"otherMethod(): number"}),
        ] {
            let sample = cancel_sample(Ok(Response::new_ok(1.into(), value.clone())), 12);
            assert_eq!(
                (sample.terminal, sample.oracle),
                (Terminal::Answered, Some(false)),
                "{value}"
            );
            assert!(!Kind::Hover.oracle(&value));
        }
        for value in [
            json!({"contents":"idOf(): number"}),
            json!({"contents":{"kind":"markdown","value":"idOf(): number"}}),
            json!({"contents":[{"language":"arkts","value":"idOf(): number"}]}),
        ] {
            assert!(Kind::Hover.oracle(&value), "{value}");
        }
    }

    #[test]
    fn a_protocol_cancel_storm_keeps_every_response_and_transport_failure() {
        for fail in [false, true] {
            let stats = with_protocol(true, |wire, ctx| {
                let mut document = DocumentDriver::new(&ctx.page_uri);
                wire.send(&document.open(PAGE).unwrap()).unwrap();
                restore_document(wire, ctx, &mut document).unwrap();
                wire.fail_requests = fail;
                cancel_storm(wire, ctx, 3).summarize()
            });
            assert_eq!(stats.count, 3);
            if fail {
                assert_eq!(stats.failed, 3);
                assert_eq!(stats.cancelled, 0);
            } else {
                assert_eq!(stats.failed, 0);
                assert_eq!(stats.cancelled + stats.oracle_passed, 3);
            }
        }
    }

    #[test]
    fn document_driver_rejects_invalid_transitions_and_version_overflow() {
        let mut document = DocumentDriver::new("file:///workload.ets");
        assert!(document.close().is_err());
        assert!(document.change(PAGE).is_err());
        document.open(PAGE).unwrap();
        assert!(document.open(PAGE).is_err());
        assert!(document.change(PAGE).is_err());
        document.change("export const changed = 1;").unwrap();
        assert_eq!(document.version, 2);
        document.close().unwrap();
        document.open(PAGE).unwrap();
        assert_eq!(document.version, 3);
        document.close().unwrap();
        document.version = i32::MAX;
        assert!(document.open(PAGE).is_err());
        assert!(document.text.is_none());
    }

    #[test]
    fn workload_sdk_overlay_is_installed_and_has_a_separate_identity() {
        let corpus = tempfile::tempdir().unwrap();
        let sdk = tempfile::tempdir().unwrap();
        write_page(corpus.path()).unwrap();
        let unlisted = "openharmony/ets/component/unlisted.d.ts";
        let source = corpus.path().join("sdk").join(unlisted);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "declare const SampleGhost: number;\n").unwrap();
        install_corpus_sdk(corpus.path(), sdk.path()).unwrap();
        assert!(!sdk.path().join(unlisted).exists());
        let files: Vec<_> = sdk_overlay_files()
            .map(|(path, _)| {
                let text =
                    std::fs::read_to_string(sdk.path().join(path.strip_prefix("sdk/").unwrap()))
                        .unwrap();
                (path, text)
            })
            .collect();
        assert_eq!(
            input_hash(
                files
                    .iter()
                    .map(|(path, text)| (path.as_str(), text.as_str()))
            ),
            sdk_overlay_hash()
        );
        let mut changed = files.clone();
        changed[0]
            .1
            .push_str("export declare const AddedApi: number;\n");
        assert_ne!(
            input_hash(
                changed
                    .iter()
                    .map(|(path, text)| (path.as_str(), text.as_str()))
            ),
            sdk_overlay_hash()
        );
        std::fs::write(corpus.path().join(SDK_OHOS_REL), "changed declaration").unwrap();
        assert!(
            install_corpus_sdk(corpus.path(), sdk.path())
                .unwrap_err()
                .contains("workload SDK input changed")
        );
    }
    #[test]
    fn relative_binary_resolves_before_child_changes_directory_and_bad_paths_fail_early() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("fake-hapx");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let corpus = root.path().join("not-created");
        let arguments = vec![
            "--binary".to_owned(),
            "fake-hapx".to_owned(),
            "--corpus-root".to_owned(),
            "not-created".to_owned(),
            "--workloads-only".to_owned(),
        ];
        let options = prepare_options(parse_options_in(arguments).unwrap(), root.path()).unwrap();
        assert_eq!(options.binary, std::fs::canonicalize(&binary).unwrap());
        assert_eq!(options.corpus_root, corpus);
        #[cfg(unix)]
        {
            let child = root.path().join("child-cwd");
            std::fs::create_dir(&child).unwrap();
            assert!(
                std::process::Command::new(&options.binary)
                    .current_dir(child)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        assert!(
            !corpus.exists(),
            "argument preparation does not create or load a corpus"
        );
        for invalid in ["missing", "."] {
            let arguments = vec![
                "--binary".to_owned(),
                invalid.to_owned(),
                "--corpus-root".to_owned(),
                corpus.display().to_string(),
            ];
            let parsed = parse_options_in(arguments).unwrap();
            assert!(prepare_options(parsed, root.path()).is_err());
            assert!(!corpus.exists());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                resolve_binary(&binary, root.path())
                    .unwrap_err()
                    .contains("executable permission")
            );
        }
        assert!(
            prepare_options(
                parse_options_in(vec![
                    "--record-reference-profile".to_owned(),
                    "profile.toml".to_owned()
                ])
                .unwrap(),
                root.path()
            )
            .is_ok()
        );
    }
}
