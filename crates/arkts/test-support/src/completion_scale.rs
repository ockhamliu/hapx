//! The completion-closure scale corpus, its oracle and its report.
//!
//! # Why this exists
//!
//! The product goal is that the native ArkTS LSP keeps answering *complete*
//! completion in very large HarmonyOS projects instead of returning truncated
//! lists because of internal file, directory, candidate or cache budgets. This
//! module measures exactly that: a unique candidate is planted at the tail of
//! the file table, in a closed file, outside the forward dependency closure and
//! inside an SDK package, and the oracle proves whether it is found. It changes
//! **no** production completion algorithm.
//!
//! # One corpus definition
//!
//! [`ScaleCorpus`] is the single definition of the synthetic large project;
//! `tests/performance/completion_scale.rs` and `examples/completion_scale_bench.rs` both
//! consume it and neither repeats its layout, its markers or its manifests.
//! Generation is a **pure function of [`ScaleSpec`]**: no clock, no randomness,
//! no environment, no network, and no read outside the directory handed to
//! [`ScaleCorpus::write`]. Identical bytes on every run and every machine.
//!
//! # Streaming generation
//!
//! A 50k-file corpus must not materialise 50k source strings. [`ScaleCorpus`]
//! stores **layout metadata only** — paths, module and group indices, anchor
//! positions, marker names — and [`ScaleCorpus::write`] renders one file's text,
//! writes it and drops it. Nothing in this module ever holds the whole corpus
//! text, and `ScaleCorpus::source_bytes` is only known after `write` has
//! observed every file.
//!
//! # What the corpus plants
//!
//! Files are spread over several modules and several source subdirectories, and
//! filler shapes cycle over interface/class-implements, `extends` inheritance,
//! an object type alias returned from a function, and a trait interface
//! implemented by a class. Four **anchor** files are planted at the sorted
//! **head** (flat index 0), **middle** (index `files/2`), **tail** (the last
//! file, which is the lexicographically greatest path) and **outside the forward
//! dependency closure** (`files/4`, imported by nobody) of the file table. Each
//! anchor exports a *bind* marker (imported by a probe), an *auto* marker
//! (never imported, so it is only reachable as a cross-file candidate) and a
//! class carrying a unique *member* marker.
//!
//! A barrel in the tail directory re-exports the bind markers, so the named
//! import path is exercised through a re-export as well as a direct file, and a
//! hermetic SDK package stub (`@kit.ScaleKit` over `@ohos.scale`) covers the
//! SDK/package axis.
//!
//! # The oracle
//!
//! [`ScaleFixture`] builds the project, preloads it through the host exactly as
//! the server's `initialize` does, opens the probe documents and answers
//! [`completion_outcome`] at each probe caret. Every answer is an
//! [`OracleAnswer`]: whether the expected candidate was found, the candidate
//! labels that matched, whether the engine reported the list complete, and the
//! **completeness reason** when it did not. `isIncomplete` is recorded, never
//! used as a substitute for the candidate being present — that is the whole
//! point of the oracle.
//!
//! The five required kinds are [`CompletionKind::Scope`], `Member`,
//! `NamedImport`, `ModulePath` and `AutoImport`, and each is queried at the
//! head, middle and tail placements at every scale. The [`Placement::Sdk`] rows
//! are additional distribution coverage for the SDK/package axis.
//!
//! # The report
//!
//! [`ScaleReport`] is the fixed machine-readable format
//! ([`REPORT_SCHEMA`]/[`REPORT_VERSION`]). It separates steady heap, per-request
//! transient peaks and RSS ([`crate::metrics`]), records source bytes, published
//! files, index retained bytes, cache accounted bytes, parse
//! executions/hits/evictions, first and hot completion latency, query-phase
//! provider reads and the completeness reason, and states where the default
//! `LoadBudget` or a candidate cap was first crossed. Memory is measured **one
//! completion request per window**: every probe gets its own window, and the
//! report names the request whose transient delta was largest rather than
//! reporting a whole-sweep high-water mark. Absolute times are **reported, never
//! asserted**: correctness, completeness, the IO boundary and the memory bound
//! are what the tests assert.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::{LoadBudget, LoadReport, ProjectLoad};
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use serde::{Deserialize, Serialize};

use crate::coords::{offset_of, position_at};
use crate::metrics;
use crate::replay;

/// The `ScaleReport` schema identifier a consumer keys on.
pub const REPORT_SCHEMA: &str = "arkts-lsp/completion-scale-report";
/// The `ScaleReport` schema version a consumer keys on.
///
/// Version 2 replaces the version-1 whole-sweep `request_peak_bytes` with an
/// isolated window per completion request ([`MemoryReport::requests`]) and the
/// largest single-request transient ([`MemoryReport::request_peak_delta_bytes`]).
/// A version-1 consumer would read `request_peak_bytes` as a different quantity,
/// so the version is bumped rather than silently redefined.
pub const REPORT_VERSION: u32 = 2;

/// The environment variable that selects the layers a run exercises, as a
/// comma-separated list of [`ScaleLayer::label`]s. Unset means
/// [`ScaleLayer::DEFAULT_TEST`].
pub const LAYERS_ENV: &str = "HAPX_SCALE_LAYERS";

/// The SDK package name the stub barrel publishes.
pub const SDK_KIT_NAME: &str = "@kit.ScaleKit";
/// The SDK `@ohos` declaration package the stub barrel forwards from.
pub const SDK_OHOS_NAME: &str = "@ohos.scale";
/// The SDK declaration's exported marker.
pub const SDK_API_MARKER: &str = "zqSdkApiMarker";
/// The typed prefix the SDK named-clause probe writes before the caret: a
/// strict prefix of [`SDK_API_MARKER`], so the clause does not bind the name it
/// is completing.
pub const SDK_API_PREFIX: &str = "zqSdkApi";

// ------------------------------------------------------------------- layers

/// The four scale layers the issue asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScaleLayer {
    /// The 1k hermetic layer: the semantic baseline every later layer is
    /// compared against.
    Scale1k,
    /// The 4k hermetic layer, sized just inside the default per-batch file
    /// limit (`DEFAULT_BATCH_FILES`).
    Scale4k,
    /// The 10k hermetic layer: the automated scale layer that must cross several
    /// batches and still publish a complete generation, whose query phase must
    /// read nothing.
    Scale10k,
    /// The 50k performance layer: explicitly opt-in, never part of the default
    /// `cargo test`.
    OptIn50k,
}

impl ScaleLayer {
    /// Every layer, smallest first.
    pub const ALL: [ScaleLayer; 4] = [
        ScaleLayer::Scale1k,
        ScaleLayer::Scale4k,
        ScaleLayer::Scale10k,
        ScaleLayer::OptIn50k,
    ];

    /// The layers the default `cargo test` runs: the semantic baseline, the
    /// layer that sits just inside the default per-batch file limit, and the
    /// 10k automated layer. All three are hermetic (a temporary directory, no
    /// external state) and together cost seconds in a debug profile; the 50k
    /// performance layer is the only one kept out of the default run.
    pub const DEFAULT_TEST: [ScaleLayer; 3] = [
        ScaleLayer::Scale1k,
        ScaleLayer::Scale4k,
        ScaleLayer::Scale10k,
    ];

    /// The hermetic layers: generated in a temporary directory from no external
    /// state, at any scale.
    pub const HERMETIC: [ScaleLayer; 3] = [
        ScaleLayer::Scale1k,
        ScaleLayer::Scale4k,
        ScaleLayer::Scale10k,
    ];

    /// The layer that only runs when explicitly requested.
    pub const OPT_IN: [ScaleLayer; 1] = [ScaleLayer::OptIn50k];

    /// The stable label a report and a comparison key on.
    pub const fn label(self) -> &'static str {
        match self {
            ScaleLayer::Scale1k => "1k",
            ScaleLayer::Scale4k => "4k",
            ScaleLayer::Scale10k => "10k",
            ScaleLayer::OptIn50k => "50k",
        }
    }

    /// Whether this layer only runs when explicitly requested.
    pub const fn is_opt_in(self) -> bool {
        matches!(self, ScaleLayer::OptIn50k)
    }

    /// The corpus shape this layer builds.
    pub const fn spec(self) -> ScaleSpec {
        match self {
            ScaleLayer::Scale1k => ScaleSpec {
                files: 1_000,
                modules: 8,
                dirs_per_module: 5,
                probes: true,
                sdk: true,
            },
            ScaleLayer::Scale4k => ScaleSpec {
                files: 4_000,
                modules: 8,
                dirs_per_module: 5,
                probes: true,
                sdk: true,
            },
            ScaleLayer::Scale10k => ScaleSpec {
                files: 10_000,
                modules: 8,
                dirs_per_module: 5,
                probes: true,
                sdk: true,
            },
            ScaleLayer::OptIn50k => ScaleSpec {
                files: 50_000,
                modules: 8,
                dirs_per_module: 5,
                probes: true,
                sdk: true,
            },
        }
    }

    /// Look a layer up by its label, or `None`.
    pub fn from_label(label: &str) -> Option<ScaleLayer> {
        ScaleLayer::ALL
            .into_iter()
            .find(|layer| layer.label() == label)
    }
}

/// The layers the environment selector asks for, in layer order.
///
/// `HAPX_SCALE_LAYERS` names them explicitly (comma-separated, whitespace
/// tolerated); an unset or empty variable means [`ScaleLayer::DEFAULT_TEST`].
/// An unknown label is a hard error rather than a silent default, because a
/// typo in a measurement command must not produce a report of the wrong scale.
pub fn requested_layers() -> Result<Vec<ScaleLayer>, String> {
    let Some(raw) = std::env::var_os(LAYERS_ENV).filter(|value| !value.is_empty()) else {
        return Ok(ScaleLayer::DEFAULT_TEST.to_vec());
    };
    let raw = raw.to_string_lossy().into_owned();
    let mut selected = Vec::new();
    for label in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let layer = ScaleLayer::from_label(label)
            .ok_or_else(|| format!("unknown scale layer {label:?} in {LAYERS_ENV}={raw:?}"))?;
        if !selected.contains(&layer) {
            selected.push(layer);
        }
    }
    if selected.is_empty() {
        return Ok(ScaleLayer::DEFAULT_TEST.to_vec());
    }
    selected.sort_by_key(|layer| {
        ScaleLayer::ALL
            .iter()
            .position(|candidate| candidate == layer)
            .unwrap_or(usize::MAX)
    });
    Ok(selected)
}

// --------------------------------------------------------------------- spec

/// The shape of one scale corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleSpec {
    /// `.ets` files in the corpus, including anchors, probes and the barrel.
    pub files: usize,
    /// Modules the project declares.
    pub modules: usize,
    /// Source subdirectories per module.
    pub dirs_per_module: usize,
    /// Whether the probe documents are written. A boundary corpus that only
    /// measures the loader keeps them off so its provider reads are exactly its
    /// source files.
    pub probes: bool,
    /// Whether the hermetic SDK package stub is written.
    pub sdk: bool,
}

impl ScaleSpec {
    /// Source groups: one directory per (module, subdirectory).
    pub const fn groups(&self) -> usize {
        self.modules * self.dirs_per_module
    }

    /// Files per group, rounded up; the last group may be short.
    pub const fn per_group(&self) -> usize {
        self.files.div_ceil(self.groups())
    }

    /// Whether the spec can be generated and carries the planted slots.
    ///
    /// The probe corpus needs room for the ten reserved files plus the anchors
    /// and their separation; a loader-boundary corpus only needs at least one
    /// file per group, because it plants no probes.
    pub const fn is_valid(&self) -> bool {
        if self.modules == 0 || self.dirs_per_module == 0 || self.files < 2 {
            return false;
        }
        if self.probes {
            self.per_group() >= SPECIAL_FILES + 2
                && self.files / 4 + 1 < self.files.saturating_sub(SPECIAL_FILES)
        } else {
            self.per_group() >= 1
        }
    }

    /// A corpus with exactly `files` source files and no probes or SDK: the
    /// shape a loader-boundary measurement needs so its provider file reads are
    /// exactly its source files.
    pub const fn boundary_files(files: usize) -> ScaleSpec {
        ScaleSpec {
            files,
            modules: 8,
            dirs_per_module: 5,
            probes: false,
            sdk: false,
        }
    }

    /// A corpus with exactly `directories` source directories (one module, one
    /// group directory per entry) and two files per directory.
    pub const fn boundary_dirs(directories: usize) -> ScaleSpec {
        ScaleSpec {
            files: directories.saturating_mul(2),
            modules: 1,
            dirs_per_module: if directories == 0 { 1 } else { directories },
            probes: false,
            sdk: false,
        }
    }
}

// ------------------------------------------------------------------- anchors

/// Where in the sorted file table an anchor is planted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// The lexicographically smallest source path.
    Head,
    /// The median flat index.
    Middle,
    /// The largest source path: the candidate a budget most easily drops.
    Tail,
    /// A file neither imported by nor importing the probe documents.
    OutsideClosure,
    /// The SDK/package axis: an SDK declaration reached through a kit barrel.
    Sdk,
}

impl Placement {
    /// The four file-table placements the oracle covers.
    pub const FILE_TABLE: [Placement; 4] = [
        Placement::Head,
        Placement::Middle,
        Placement::Tail,
        Placement::OutsideClosure,
    ];

    /// The three placements the success contract names.
    pub const HEAD_MIDDLE_TAIL: [Placement; 3] =
        [Placement::Head, Placement::Middle, Placement::Tail];

    /// The title-cased fragment every planted name is built from.
    const fn title(self) -> &'static str {
        match self {
            Placement::Head => "Head",
            Placement::Middle => "Mid",
            Placement::Tail => "Tail",
            Placement::OutsideClosure => "Outside",
            Placement::Sdk => "Sdk",
        }
    }

    /// The lower-case fragment every planted member name is built from.
    const fn lower(self) -> &'static str {
        match self {
            Placement::Head => "head",
            Placement::Middle => "mid",
            Placement::Tail => "tail",
            Placement::OutsideClosure => "outside",
            Placement::Sdk => "sdk",
        }
    }

    /// The typed prefix a scope probe writes before the caret. Long enough that
    /// only the anchor's own bind marker survives the candidate pass's prefix
    /// **and** scattered-subsequence ranks — a shorter `Zq{Title}` would
    /// subsequence-match the filler names (`ZqTail` matches `ZqTraitHolder`),
    /// so the planted candidate would no longer be the unique one.
    pub fn scope_prefix(self) -> String {
        format!("Zq{}Bind", self.title())
    }

    /// The typed prefix a named-import probe writes before the caret.
    pub fn named_prefix(self) -> String {
        format!("Zq{}Bind", self.title())
    }

    /// The typed prefix an auto-import probe writes before the caret.
    pub fn auto_prefix(self) -> String {
        format!("Zq{}Auto", self.title())
    }

    /// The exported constant a probe imports so the name is a *scope* symbol.
    pub fn bind_marker(self) -> String {
        format!("Zq{}BindMarker", self.title())
    }

    /// The exported constant no probe imports, so the name is only reachable as
    /// a cross-file candidate.
    pub fn auto_marker(self) -> String {
        format!("Zq{}AutoMarker", self.title())
    }

    /// The class carrying [`member_marker`](Self::member_marker).
    pub fn class_name(self) -> String {
        format!("Zq{}Class", self.title())
    }

    /// The member prefix a probe types before the member completion caret.
    pub fn member_prefix(self) -> String {
        format!("zq{}Member", self.lower())
    }

    /// The class member a member completion must find.
    pub fn member_marker(self) -> String {
        format!("zq{}MemberMarker", self.lower())
    }
}

// --------------------------------------------------------------------- kinds

/// The completion sources the oracle covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompletionKind {
    /// An unqualified name visible at the caret.
    Scope,
    /// A member of the type named before the `.`.
    Member,
    /// A public name inside an `import { … }` clause.
    NamedImport,
    /// A module specifier inside `from '…'`.
    ModulePath,
    /// A cross-file export offered for an unbound name.
    AutoImport,
}

impl CompletionKind {
    /// Every kind, in the order a report lists them.
    pub const ALL: [CompletionKind; 5] = [
        CompletionKind::Scope,
        CompletionKind::Member,
        CompletionKind::NamedImport,
        CompletionKind::ModulePath,
        CompletionKind::AutoImport,
    ];

    /// The stable lower-case label a report and a comparison key on.
    pub const fn label(self) -> &'static str {
        match self {
            CompletionKind::Scope => "scope",
            CompletionKind::Member => "member",
            CompletionKind::NamedImport => "named-import",
            CompletionKind::ModulePath => "module-path",
            CompletionKind::AutoImport => "auto-import",
        }
    }
}

// --------------------------------------------------------------- the corpus

/// Files reserved for the barrels, probes and the tail anchor.
const SPECIAL_FILES: usize = 10;

/// The reserved file names, in the flat index order they occupy. The order is
/// also the lexicographic order inside the tail directory, so `zz_tail.ets` is
/// the greatest source path in the corpus.
const SPECIAL_NAMES: [&str; SPECIAL_FILES] = [
    "zz_barrel.ets",
    "zz_probe_auto.ets",
    "zz_probe_member.ets",
    "zz_probe_named.ets",
    "zz_probe_path0.ets",
    "zz_probe_path1.ets",
    "zz_probe_path2.ets",
    "zz_probe_scope.ets",
    "zz_probe_sdk.ets",
    "zz_tail.ets",
];

/// The SDK stub's `@ohos` declaration, relative to the SDK root.
const SDK_OHOS_REL: &str = "openharmony/ets/api/@ohos.scale.d.ts";
/// The SDK stub's kit barrel, relative to the SDK root.
const SDK_KIT_REL: &str = "openharmony/ets/kits/@kit.ScaleKit.d.ts";

/// The typed prefix the auto-import cap probe writes.
const AUTO_CAP_PREFIX: &str = "Zq";

/// One planted completion query: a caret in one probe document and the
/// candidate it must offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryProbe {
    /// The completion source under test.
    pub kind: CompletionKind,
    /// The file-table (or SDK) placement.
    pub placement: Placement,
    /// The probe document, project-relative.
    pub document: PathBuf,
    /// The whole-word text located in the document; the caret follows it.
    pub needle: String,
    /// Which occurrence of the needle the caret follows.
    pub occurrence: usize,
    /// The candidate label expected at the caret.
    pub marker: String,
    /// Whether the marker is matched as a substring (`module-path`, where the
    /// label is a specifier) rather than by equality.
    pub contains: bool,
}

/// A candidate-cap boundary probe: a typed prefix that matches far more
/// candidates than the production cap, so a correct answer must reach the cap
/// **and** report the list incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapProbe {
    /// The completion source under test.
    pub kind: CompletionKind,
    /// The stable label a report keys on.
    pub label: String,
    /// The probe document, project-relative.
    pub document: PathBuf,
    /// The whole-word text located in the document; the caret follows it.
    pub needle: String,
    /// The production cap the answer must reach.
    pub limit: usize,
}

/// What one cap probe observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapObservation {
    /// The probe's label.
    pub label: String,
    /// The completion source.
    pub kind: CompletionKind,
    /// The production cap the probe targets.
    pub limit: usize,
    /// How many items the answer had. For `module-path` the answer is only
    /// specifiers, so `items == limit` is the cap exactly; for `auto-import`
    /// the answer also carries scope symbols and keywords, so `items >= limit`
    /// is the observable.
    pub items: usize,
    /// Whether the answer reached the cap.
    pub reached: bool,
    /// Whether the engine reported the whole list. The cap boundary is only
    /// honestly handled when this is `false`.
    pub complete: bool,
    /// The concrete completeness reason.
    pub reason: String,
}

/// What one generated corpus holds, once written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleSummary {
    /// `.ets` files written.
    pub files: usize,
    /// Total source bytes of those files.
    pub source_bytes: u64,
    /// Directories any written file lives under (including the project root).
    pub directories: usize,
}

/// The generated project, held as layout metadata only.
///
/// No source string is retained: [`write`](Self::write) renders each file,
/// writes it and drops it.
#[derive(Debug, Clone)]
pub struct ScaleCorpus {
    spec: ScaleSpec,
    probes: Vec<QueryProbe>,
}

impl ScaleCorpus {
    /// Build the corpus for `spec`, or `None` when the spec cannot carry the
    /// planted slots.
    pub fn new(spec: ScaleSpec) -> Option<ScaleCorpus> {
        if !spec.is_valid() {
            return None;
        }
        let corpus = ScaleCorpus {
            spec,
            probes: Vec::new(),
        };
        let probes = corpus.build_probes();
        Some(ScaleCorpus { spec, probes })
    }

    /// The shape this corpus was generated from.
    pub const fn spec(&self) -> ScaleSpec {
        self.spec
    }

    /// The planted queries, in report order.
    pub fn probes(&self) -> &[QueryProbe] {
        &self.probes
    }

    /// The candidate-cap boundary probe.
    ///
    /// A relative module-path answer is now capped over the typed directory's
    /// direct children only, so no planted corpus (25 files per directory) can
    /// reach that cap — the hermetic feature test drives it with 257 children.
    /// The auto-import cap stays a scale-corpus probe: its candidate list is the
    /// project-wide export catalog. The cap is read from the production
    /// constant rather than copied, so a cap that moves moves this probe.
    pub fn cap_probes(&self) -> Vec<CapProbe> {
        if !self.spec.probes {
            return Vec::new();
        }
        vec![CapProbe {
            kind: CompletionKind::AutoImport,
            label: "auto-import-cap".to_string(),
            document: self.special_path("zz_probe_auto.ets"),
            needle: format!("= {AUTO_CAP_PREFIX}"),
            limit: arkts_lsp::features::completion::MAX_AUTO_IMPORT_COMPLETIONS,
        }]
    }

    /// The absolute flat index of one placement's anchor.
    pub const fn anchor_index(&self, placement: Placement) -> usize {
        match placement {
            Placement::Head => 0,
            Placement::Middle => self.spec.files / 2,
            Placement::Tail => self.spec.files - 1,
            Placement::OutsideClosure => self.spec.files / 4,
            Placement::Sdk => 0,
        }
    }

    /// One file's project-relative path.
    pub fn relative_path(&self, index: usize) -> PathBuf {
        let per_group = self.spec.per_group();
        let group = index / per_group;
        let module = group / self.spec.dirs_per_module;
        let group_in_module = group % self.spec.dirs_per_module;
        let special = self.spec.files.saturating_sub(SPECIAL_FILES);
        let reserved = self.spec.probes && index >= special;
        let name = if reserved && index - special < SPECIAL_NAMES.len() {
            SPECIAL_NAMES[index - special].to_string()
        } else {
            format!("f{index:06}.ets")
        };
        PathBuf::from(format!("m{module:02}"))
            .join("src/main/ets")
            .join(format!("g{group_in_module:03}"))
            .join(name)
    }

    /// The project-relative path of one placement's anchor file.
    pub fn anchor_relative(&self, placement: Placement) -> PathBuf {
        self.relative_path(self.anchor_index(placement))
    }

    /// The project-relative path of one reserved file.
    fn special_path(&self, name: &str) -> PathBuf {
        let offset = SPECIAL_NAMES
            .iter()
            .position(|candidate| *candidate == name)
            .expect("every reserved name is in SPECIAL_NAMES");
        self.relative_path(self.spec.files - SPECIAL_FILES + offset)
    }

    /// The directory the probe documents (and every reserved file) live in.
    pub fn special_dir(&self) -> PathBuf {
        self.special_path(SPECIAL_NAMES[0])
            .parent()
            .expect("a reserved file has a parent")
            .to_path_buf()
    }

    /// The project-relative paths of every probe document, without repetition.
    pub fn probe_relatives(&self) -> Vec<PathBuf> {
        let mut seen = BTreeSet::new();
        let mut documents = Vec::new();
        for probe in &self.probes {
            if seen.insert(probe.document.clone()) {
                documents.push(probe.document.clone());
            }
        }
        documents
    }

    /// The module directory names, in declaration order.
    pub fn module_names(&self) -> Vec<String> {
        (0..self.spec.modules)
            .map(|module| format!("m{module:02}"))
            .collect()
    }

    /// One module's `module.json5` `srcEntry`, relative to the module's `ets`
    /// directory. The first non-special file of the module, clamped to the last
    /// file the corpus actually contains (a corpus smaller than the declared
    /// module count still gets an entry for every module).
    pub fn module_entry(&self, module: usize) -> String {
        let per_group = self.spec.per_group();
        let first = module * self.spec.dirs_per_module * per_group;
        let last = self.spec.files.saturating_sub(1);
        self.relative_path(first.min(last))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "index.ets".to_string())
    }

    /// The relative module specifier from the probe directory to `target`, with
    /// the `.ets` extension stripped. The one definition of every planted
    /// import path.
    ///
    /// A target in the probe directory is spelled `./name`, never a bare
    /// `name`: the bare form is the *package* rung of the specifier ladder and
    /// would not resolve back to the sibling file.
    fn specifier_to(&self, target: &Path) -> String {
        let probe_dir = self.special_dir();
        let from_parts: Vec<_> = probe_dir.components().collect();
        let target_parts: Vec<_> = target.components().collect();
        let common = from_parts
            .iter()
            .zip(target_parts.iter())
            .take_while(|(left, right)| left == right)
            .count();
        let ups = from_parts.len() - common;
        let mut path: String = target_parts[common..]
            .iter()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<String>>()
            .join("/");
        if let Some(stripped) = path.strip_suffix(".ets") {
            path = stripped.to_string();
        }
        if path.is_empty() {
            path.push('.');
        }
        if ups == 0 {
            format!("./{path}")
        } else {
            format!("{}{path}", "../".repeat(ups))
        }
    }

    /// The module specifier from the probe directory to one placement's anchor.
    pub fn specifier_to_anchor(&self, placement: Placement) -> String {
        self.specifier_to(&self.anchor_relative(placement))
    }

    /// A probe document's text, rendered on demand.
    pub fn probe_text(&self, probe: &QueryProbe) -> String {
        self.document_text(&probe.document)
    }

    /// A document's text by its project-relative path.
    pub fn document_text(&self, relative: &Path) -> String {
        let name = relative
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        self.special_text(name)
    }

    /// The text of one reserved file, by its file name.
    ///
    /// This is the single renderer both [`write`](Self::write) and
    /// [`probe_text`](Self::probe_text) call, so what the oracle queries is
    /// byte-for-byte what was written.
    fn special_text(&self, name: &str) -> String {
        match name {
            "zz_barrel.ets" => self.barrel_text(),
            "zz_probe_scope.ets" => self.scope_probe_text(),
            "zz_probe_member.ets" => self.member_probe_text(),
            "zz_probe_named.ets" => self.named_probe_text(),
            "zz_probe_path0.ets" => self.path_probe_text(Placement::Head),
            "zz_probe_path1.ets" => self.path_probe_text(Placement::Middle),
            "zz_probe_path2.ets" => self.path_probe_text(Placement::Tail),
            "zz_probe_auto.ets" => self.auto_probe_text(),
            "zz_probe_sdk.ets" => self.sdk_probe_text(),
            "zz_tail.ets" => self.anchor_text(Placement::Tail),
            _ => String::new(),
        }
    }

    /// One anchor's source: a bind marker, an auto marker and a class with a
    /// unique member.
    fn anchor_text(&self, placement: Placement) -> String {
        let bind = placement.bind_marker();
        let auto = placement.auto_marker();
        let class = placement.class_name();
        let member = placement.member_marker();
        format!(
            "export const {bind} = 1;\n\
             export const {auto} = 2;\n\
             export class {class} {{\n\
             \x20 {member}(): number {{ return 1; }}\n\
             }}\n"
        )
    }

    /// The barrel re-exporting every bind marker, so a named import can reach
    /// them through a re-export as well as a direct file.
    fn barrel_text(&self) -> String {
        let mut out = String::new();
        for placement in Placement::FILE_TABLE {
            let specifier = self.specifier_to_anchor(placement);
            let _ = writeln!(
                out,
                "export {{ {} }} from '{specifier}';",
                placement.bind_marker()
            );
        }
        out
    }

    /// The scope probe: every bind marker imported, then one unqualified use of
    /// each prefix.
    fn scope_probe_text(&self) -> String {
        let mut out = String::new();
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "import {{ {} }} from '{}';",
                placement.bind_marker(),
                self.specifier_to_anchor(placement)
            );
        }
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "const zqProbeScope{} = {}",
                placement.title(),
                placement.scope_prefix()
            );
        }
        out
    }

    /// The member probe: every anchor class imported, then one member access per
    /// prefix.
    fn member_probe_text(&self) -> String {
        let mut out = String::new();
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "import {{ {} }} from '{}';",
                placement.class_name(),
                self.specifier_to_anchor(placement)
            );
        }
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "const zqProbeMember{} = {}.{}",
                placement.title(),
                placement.class_name(),
                placement.member_prefix()
            );
        }
        out
    }

    /// The named-import probe: one clause per anchor, each with a typed prefix.
    fn named_probe_text(&self) -> String {
        let mut out = String::new();
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "import {{ {} }} from '{}';",
                placement.named_prefix(),
                self.specifier_to_anchor(placement)
            );
        }
        out
    }

    /// The module-path probe for one placement: the full specifier less its last
    /// character is typed inside the quotes, so the answer is the typed
    /// directory's matching direct child (a file name, suffix dropped).
    fn path_probe_text(&self, placement: Placement) -> String {
        let specifier = self.specifier_to_anchor(placement);
        let typed = typed_specifier(&specifier);
        format!("import {{ zqProbe }} from '{typed}';\n")
    }

    /// The auto-import probe: no imports at all, so every planted name is
    /// unbound and only a cross-file candidate can answer it. The last line
    /// types the two-character prefix `Zq`, which matches far more exports than
    /// [`MAX_AUTO_IMPORT_COMPLETIONS`](arkts_lsp::features::completion::MAX_AUTO_IMPORT_COMPLETIONS):
    /// the candidate-cap boundary probe.
    fn auto_probe_text(&self) -> String {
        let mut out = String::new();
        for placement in Placement::FILE_TABLE {
            let _ = writeln!(
                out,
                "const zqProbeAuto{} = {}",
                placement.title(),
                placement.auto_prefix()
            );
        }
        let _ = writeln!(out, "const zqProbeAutoCap = {AUTO_CAP_PREFIX}");
        out
    }

    /// The SDK probe: a named clause and a member access over the kit barrel.
    fn sdk_probe_text(&self) -> String {
        // The named clause types a *prefix* of the marker, never the marker
        // itself: a clause that already binds the name would exclude it from
        // its own candidate list, and the probe would then measure nothing.
        format!(
            "import {{ {SDK_API_PREFIX} }} from '{SDK_KIT_NAME}';\n\
             import {{ ZqSdkApiClass }} from '{SDK_KIT_NAME}';\n\
             const zqProbeSdkMember = ZqSdkApiClass.zqSdkApi\n"
        )
    }

    /// The SDK stub's files as `(path relative to the SDK root, text)`.
    pub fn sdk_files(&self) -> Vec<(PathBuf, String)> {
        if !self.spec.sdk {
            return Vec::new();
        }
        vec![
            (
                PathBuf::from(SDK_OHOS_REL),
                format!(
                    "export declare const {SDK_API_MARKER}: number;\n\
                     export declare class ZqSdkApiClass {{\n\
                     \x20 zqSdkApiMember(): number;\n\
                     }}\n"
                ),
            ),
            (
                PathBuf::from(SDK_KIT_REL),
                format!(
                    "import {{ {SDK_API_MARKER}, ZqSdkApiClass }} from '{SDK_OHOS_NAME}';\n\
                     export {{ {SDK_API_MARKER}, ZqSdkApiClass }};\n"
                ),
            ),
        ]
    }

    /// The SDK root below a project root.
    pub fn sdk_root(project_root: &Path) -> PathBuf {
        project_root.join("sdk")
    }

    /// The planted queries, in report order.
    fn build_probes(&self) -> Vec<QueryProbe> {
        if !self.spec.probes {
            return Vec::new();
        }
        let mut probes = Vec::new();
        let mut push = |kind: CompletionKind,
                        placement: Placement,
                        document: &str,
                        needle: String,
                        marker: String,
                        contains: bool| {
            probes.push(QueryProbe {
                kind,
                placement,
                document: self.special_path(document),
                needle,
                occurrence: 0,
                marker,
                contains,
            });
        };
        for placement in Placement::FILE_TABLE {
            let bind = placement.bind_marker();
            push(
                CompletionKind::Scope,
                placement,
                "zz_probe_scope.ets",
                format!("= {}", placement.scope_prefix()),
                bind,
                false,
            );
        }
        for placement in Placement::FILE_TABLE {
            push(
                CompletionKind::Member,
                placement,
                "zz_probe_member.ets",
                format!("{}.{}", placement.class_name(), placement.member_prefix()),
                placement.member_marker(),
                false,
            );
        }
        for placement in Placement::FILE_TABLE {
            push(
                CompletionKind::NamedImport,
                placement,
                "zz_probe_named.ets",
                format!("{{ {}", placement.named_prefix()),
                placement.bind_marker(),
                false,
            );
        }
        for (index, placement) in Placement::HEAD_MIDDLE_TAIL.into_iter().enumerate() {
            let specifier = self.specifier_to_anchor(placement);
            // The typed prefix names the directory plus a partial child, so the
            // candidate is the child's own name, not the whole specifier.
            let child = specifier
                .rsplit('/')
                .next()
                .unwrap_or(specifier.as_str())
                .to_string();
            push(
                CompletionKind::ModulePath,
                placement,
                &format!("zz_probe_path{index}.ets"),
                typed_specifier(&specifier),
                child,
                false,
            );
        }
        for placement in Placement::FILE_TABLE {
            push(
                CompletionKind::AutoImport,
                placement,
                "zz_probe_auto.ets",
                format!("= {}", placement.auto_prefix()),
                placement.auto_marker(),
                false,
            );
        }
        push(
            CompletionKind::NamedImport,
            Placement::Sdk,
            "zz_probe_sdk.ets",
            format!("{{ {SDK_API_PREFIX}"),
            SDK_API_MARKER.to_string(),
            false,
        );
        push(
            CompletionKind::Member,
            Placement::Sdk,
            "zz_probe_sdk.ets",
            "ZqSdkApiClass.zqSdkApi".to_string(),
            "zqSdkApiMember".to_string(),
            false,
        );
        probes
    }

    /// Write the whole project below `root`, streaming one file at a time.
    ///
    /// Manifests first, then every source file in flat index order; each
    /// source string is rendered, written and dropped before the next is
    /// rendered. Never writes outside `root`.
    pub fn write(&self, root: &Path) -> io::Result<ScaleSummary> {
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        let mut source_bytes: u64 = 0;
        let mut write_text = |relative: PathBuf, text: &str| -> io::Result<()> {
            let path = root.join(&relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
                directories.insert(parent.to_path_buf());
            }
            std::fs::write(path, text)
        };
        write_text(
            PathBuf::from("build-profile.json5"),
            &replay::build_profile_text_for(&self.module_names()),
        )?;
        write_text(
            PathBuf::from("AppScope/app.json5"),
            &replay::app_scope_body(),
        )?;
        for (module, name) in self.module_names().iter().enumerate() {
            let entry = self.module_entry(module);
            let kind = if module == 0 { "har" } else { "entry" };
            write_text(
                PathBuf::from(name).join("src/main/module.json5"),
                &replay::module_manifest_text_for(name, kind, &entry),
            )?;
            write_text(
                PathBuf::from(name).join("oh-package.json5"),
                &replay::oh_package_text_for(name, "{}"),
            )?;
        }
        let sdk_root = ScaleCorpus::sdk_root(Path::new(""));
        for (relative, text) in self.sdk_files() {
            write_text(sdk_root.join(relative), &text)?;
        }
        let special = self.spec.files.saturating_sub(SPECIAL_FILES);
        for index in 0..self.spec.files {
            let relative = self.relative_path(index);
            let name = relative
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            let text = if self.spec.probes && index >= special {
                self.special_text(&name)
            } else if index == self.anchor_index(Placement::Head) {
                self.anchor_text(Placement::Head)
            } else if index == self.anchor_index(Placement::Middle) {
                self.anchor_text(Placement::Middle)
            } else if index == self.anchor_index(Placement::OutsideClosure) {
                self.anchor_text(Placement::OutsideClosure)
            } else {
                filler_text(index)
            };
            source_bytes += text.len() as u64;
            write_text(relative, &text)?;
        }
        Ok(ScaleSummary {
            files: self.spec.files,
            source_bytes,
            directories: directories.len(),
        })
    }
}

/// The typed prefix of a specifier: the whole specifier without its last
/// character, so the expected candidate is a prefix match of what was typed.
fn typed_specifier(specifier: &str) -> String {
    let mut chars = specifier.chars();
    chars.next_back();
    let typed = chars.as_str();
    if typed.is_empty() {
        specifier.to_string()
    } else {
        typed.to_string()
    }
}

/// One filler file's text. The shape cycles over four declaration forms the
/// issue names: interface + class implement, `extends` inheritance, an object
/// type alias returned from a function, and a trait interface implemented by a
/// class.
fn filler_text(index: usize) -> String {
    match index % 4 {
        0 => format!(
            "export interface ZqShape{index} {{ zqField{index}: number; }}\n\
             export class ZqImpl{index} implements ZqShape{index} {{\n\
             \x20 zqField{index}: number = {index};\n\
             }}\n"
        ),
        1 => format!(
            "export class ZqBase{index} {{ zqBase{index}(): number {{ return {index}; }} }}\n\
             export class ZqDerived{index} extends ZqBase{index} {{\n\
             \x20 override zqBase{index}(): number {{ return {index}; }}\n\
             }}\n"
        ),
        2 => format!(
            "export type ZqObject{index} = {{ zqKey{index}: string }};\n\
             export function zqMake{index}(): ZqObject{index} {{\n\
             \x20 return {{ zqKey{index}: 'zq{index}' }};\n\
             }}\n"
        ),
        _ => format!(
            "export interface ZqTrait{index} {{ zqTrait{index}(): number; }}\n\
             export class ZqTraitHolder{index} implements ZqTrait{index} {{\n\
             \x20 zqTrait{index}(): number {{ return {index}; }}\n\
             }}\n"
        ),
    }
}

// -------------------------------------------------------------------- oracle

/// What one oracle query observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleAnswer {
    /// The completion source under test.
    pub kind: CompletionKind,
    /// The file-table (or SDK) placement.
    pub placement: Placement,
    /// The probe document the caret was in, project-relative.
    pub document: PathBuf,
    /// The candidate label the oracle required.
    pub marker: String,
    /// Whether the marker was present in the answer's labels.
    pub found: bool,
    /// Whether the engine reported the whole list (`!isIncomplete`).
    pub complete: bool,
    /// How many items the answer had.
    pub items: usize,
    /// The matching labels, in answer order.
    pub matched: Vec<String>,
    /// The concrete reason the answer is not complete, or `"complete"`.
    pub completeness_reason: String,
}

/// One baseline-versus-layer verdict difference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleDivergence {
    /// The completion source.
    pub kind: CompletionKind,
    /// The placement.
    pub placement: Placement,
    /// Whether the baseline found the candidate.
    pub baseline_found: bool,
    /// Whether this layer found the candidate.
    pub layer_found: bool,
    /// This layer's concrete completeness reason.
    pub completeness_reason: String,
}

/// The verdict differences between two answer sets, row by row.
///
/// A row agrees when either both found the candidate or both did not. A row the
/// baseline found and the layer lost is a regression **unless** the layer's
/// answer carries a concrete incompleteness reason, in which case it is a
/// reported budget gap — the caller decides which; this function classifies.
pub fn divergences_between(
    layer: &[OracleAnswer],
    baseline: &[OracleAnswer],
) -> Vec<OracleDivergence> {
    let mut divergences = Vec::new();
    for answer in layer {
        let Some(reference) = baseline
            .iter()
            .find(|other| other.kind == answer.kind && other.placement == answer.placement)
        else {
            continue;
        };
        if reference.found == answer.found {
            continue;
        }
        divergences.push(OracleDivergence {
            kind: answer.kind,
            placement: answer.placement,
            baseline_found: reference.found,
            layer_found: answer.found,
            completeness_reason: answer.completeness_reason.clone(),
        });
    }
    divergences
}

/// A placement's stable label.
pub fn placement_label(placement: Placement) -> &'static str {
    match placement {
        Placement::Head => "head",
        Placement::Middle => "middle",
        Placement::Tail => "tail",
        Placement::OutsideClosure => "outside-closure",
        Placement::Sdk => "sdk",
    }
}

/// A fault a failure-path test injects into a generated corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Overwrite the tail anchor with invalid UTF-8, so its text read fails.
    UnreadableTailAnchor,
    /// Replace a module's manifest with a body that is not json5.
    CorruptModuleManifest,
    /// Remove the kit barrel so `@kit.ScaleKit` has no entry to load.
    IncompleteSdk,
}

impl Fault {
    /// The fault's stable label for a report or a test name.
    pub const fn label(self) -> &'static str {
        match self {
            Fault::UnreadableTailAnchor => "unreadable-tail-anchor",
            Fault::CorruptModuleManifest => "corrupt-module-manifest",
            Fault::IncompleteSdk => "incomplete-sdk",
        }
    }
}

/// A generated project in its own temporary directory, with a preloaded host.
///
/// The tree is reclaimed with the fixture; nothing is read outside it.
pub struct ScaleFixture {
    /// The corpus definition.
    pub corpus: ScaleCorpus,
    /// The project root on disk.
    pub root: PathBuf,
    /// The corpus as written (files, source bytes, directories).
    pub summary: ScaleSummary,
    /// The preload's self-report.
    pub load: ProjectLoad,
    /// Project issues manifest discovery recorded for the generated tree.
    pub project_issues: usize,
    /// The budget the host was built with.
    pub budget: LoadBudget,
    host: AnalysisHost,
    _tempdir: tempfile::TempDir,
}

impl ScaleFixture {
    /// Build, write and preload the corpus for `layer` with the default budget.
    pub fn for_layer(layer: ScaleLayer) -> ScaleFixture {
        ScaleFixture::with_budget(layer.spec(), LoadBudget::default())
    }

    /// Build, write and preload `spec` with an explicit budget.
    pub fn with_budget(spec: ScaleSpec, budget: LoadBudget) -> ScaleFixture {
        ScaleFixture::with_budget_and_fault(spec, budget, None)
    }

    /// Build, write, optionally fault and preload `spec` with an explicit
    /// budget.
    pub fn with_budget_and_fault(
        spec: ScaleSpec,
        budget: LoadBudget,
        fault: Option<Fault>,
    ) -> ScaleFixture {
        ScaleFixture::with_budget_fault_and_cache(spec, budget, fault, None)
    }

    /// [`with_budget_and_fault`](Self::with_budget_and_fault) with an explicit
    /// **cache** budget.
    ///
    /// `cache_bytes` sets both the parse cache and the semantic cache to the
    /// same budget — `Some(0)` is the cache-off reference and `None` keeps the
    /// production defaults — so the cross-slice acceptance harness can run one
    /// script under `none`/`small`/`default` and require byte-identical answers.
    pub fn with_cache_budget(
        spec: ScaleSpec,
        load_budget: LoadBudget,
        cache_bytes: Option<usize>,
    ) -> ScaleFixture {
        ScaleFixture::with_budget_fault_and_cache(spec, load_budget, None, cache_bytes)
    }

    /// The one constructor every other one delegates to.
    pub fn with_budget_fault_and_cache(
        spec: ScaleSpec,
        budget: LoadBudget,
        fault: Option<Fault>,
        cache_bytes: Option<usize>,
    ) -> ScaleFixture {
        let corpus = ScaleCorpus::new(spec).expect("the spec carries the planted slots");
        let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
        let root = tempdir.path().to_path_buf();
        let summary = corpus.write(&root).expect("write the synthetic project");
        assert_eq!(summary.files, spec.files);
        if let Some(fault) = fault {
            inject_fault(&corpus, &root, fault);
        }
        let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
        let project_issues = project.issues.len();
        let sdk = if spec.sdk {
            Arc::new(SdkModel::load(&FsLoaderIo, ScaleCorpus::sdk_root(&root)))
        } else {
            Arc::new(SdkModel::empty())
        };
        let mut host = AnalysisHost::new(project, sdk).with_load_budget(budget);
        if let Some(bytes) = cache_bytes {
            host = host
                .with_parse_cache_budget(bytes)
                .with_semantic_cache_budget(bytes);
        }
        let load = host.preload_project();
        // The probe documents are opened from the corpus renderer, so the
        // oracle's text and the written file are the same bytes. Opening is the
        // editor overlay, not a query: it performs no provider read.
        for relative in corpus.probe_relatives() {
            let path = root.join(&relative);
            let name = relative
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            let text = corpus.special_text(&name);
            let uri = path_to_uri(&path);
            host.open(Document::from_path(uri, &path, 1, text));
        }
        ScaleFixture {
            corpus,
            root,
            summary,
            load,
            project_issues,
            budget,
            host,
            _tempdir: tempdir,
        }
    }

    /// Whether the preload proved the whole target table.
    pub fn inputs_complete(&self) -> bool {
        !self.load.report.truncated
            && self.load.report.failures.is_empty()
            && self.host.project_inputs_complete()
    }

    /// A snapshot of the preloaded host.
    pub fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    /// The host itself, for a harness that must mutate it (
    /// lifecycle gate edits and closes documents inside one session).
    pub fn host_mut(&mut self) -> &mut AnalysisHost {
        &mut self.host
    }

    /// Answer one probe against a frozen snapshot.
    pub fn answer(&self, snapshot: &AnalysisSnapshot, probe: &QueryProbe) -> OracleAnswer {
        let path = self.root.join(&probe.document);
        let uri = path_to_uri(&path);
        let text = self.corpus.probe_text(probe);
        let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
        let outcome = completion_outcome(snapshot, &uri, position_at(&text, at));
        let matched: Vec<String> = outcome
            .items
            .iter()
            .filter(|item| {
                let name = item.filter_text.as_deref().unwrap_or(&item.label);
                if probe.contains {
                    name.contains(&probe.marker)
                } else {
                    name == probe.marker
                }
            })
            .map(|item| {
                item.filter_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone())
            })
            .collect();
        OracleAnswer {
            kind: probe.kind,
            placement: probe.placement,
            document: probe.document.clone(),
            marker: probe.marker.clone(),
            found: !matched.is_empty(),
            complete: outcome.complete,
            items: outcome.items.len(),
            matched,
            completeness_reason: completeness_reason(snapshot, outcome.complete),
        }
    }

    /// Run every probe once and return the answers.
    pub fn oracle(&self, snapshot: &AnalysisSnapshot) -> Vec<OracleAnswer> {
        self.corpus
            .probes()
            .iter()
            .map(|probe| self.answer(snapshot, probe))
            .collect()
    }

    /// Answer one candidate-cap probe against a frozen snapshot.
    pub fn cap_answer(&self, snapshot: &AnalysisSnapshot, probe: &CapProbe) -> CapObservation {
        let path = self.root.join(&probe.document);
        let uri = path_to_uri(&path);
        let text = self.corpus.document_text(&probe.document);
        let at = offset_of(&text, &probe.needle, 0) + probe.needle.len();
        let outcome = completion_outcome(snapshot, &uri, position_at(&text, at));
        let reason = completeness_reason(snapshot, outcome.complete);
        CapObservation {
            label: probe.label.clone(),
            kind: probe.kind,
            limit: probe.limit,
            items: outcome.items.len(),
            reached: outcome.items.len() >= probe.limit,
            complete: outcome.complete,
            reason,
        }
    }

    /// Run every candidate-cap probe.
    pub fn cap_observations(&self, snapshot: &AnalysisSnapshot) -> Vec<CapObservation> {
        self.corpus
            .cap_probes()
            .iter()
            .map(|probe| self.cap_answer(snapshot, probe))
            .collect()
    }
}

/// Write one fault into a generated tree. Returns nothing: a fault that could
/// not be injected is a fixture bug and panics.
fn inject_fault(corpus: &ScaleCorpus, root: &Path, fault: Fault) {
    match fault {
        Fault::UnreadableTailAnchor => {
            let path = root.join(corpus.anchor_relative(Placement::Tail));
            std::fs::write(&path, [0xff, 0xfe, 0xfd, 0x00])
                .expect("overwrite the tail anchor with invalid UTF-8");
        }
        Fault::CorruptModuleManifest => {
            let path = root.join("m00/src/main/module.json5");
            std::fs::write(&path, "{ this is not json5 ]")
                .expect("write a corrupt module manifest");
        }
        Fault::IncompleteSdk => {
            let path = root.join(ScaleCorpus::sdk_root(Path::new("")).join(SDK_KIT_REL));
            std::fs::remove_file(&path).expect("remove the kit barrel");
        }
    }
}

/// The concrete reason an answer is not the whole one, or `"complete"`.
///
/// The readings are the *surfaces* the completion entry folds into
/// `isIncomplete`: the project input table, the SDK ambient bootstrap and the
/// import catalog's coverage gaps. Nothing here re-derives whether a candidate
/// should have been present — that is the oracle's job and it is deliberately
/// separate.
pub fn completeness_reason(snapshot: &AnalysisSnapshot, answer_complete: bool) -> String {
    if answer_complete {
        return "complete".to_string();
    }
    let inputs = snapshot.input_completeness();
    let catalog = snapshot.import_catalog();
    let coverage = catalog.coverage();
    let gaps: Vec<String> = coverage.gaps.iter().map(|gap| format!("{gap:?}")).collect();
    format!(
        "answer=incomplete project_inputs={}/{} truncated={} failures={} \
         sdk_ambient_incomplete={} watcher_degraded={} \
         project_loaded={}/{} sdk_loaded={}/{} module_list_complete={} \
         catalog_complete={} truncated_modules={} catalog_gaps=[{}]",
        inputs.loaded,
        inputs.targets,
        inputs.truncated,
        inputs.failures,
        inputs.sdk_ambient_incomplete,
        inputs.watcher_degraded,
        coverage.project_loaded,
        coverage.project_files,
        coverage.sdk_loaded,
        coverage.sdk_packages,
        coverage.module_list_complete,
        coverage.complete,
        coverage.truncated_modules,
        gaps.join(", "),
    )
}

// -------------------------------------------------------------------- budget

/// Which declared limit a load crossed first, and the observed count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetCrossing {
    /// The limit's name, or `"none"`.
    pub limit: String,
    /// The count the load observed.
    pub observed: usize,
    /// The declared limit.
    pub budget: usize,
    /// Whether the load reported itself truncated.
    pub truncated: bool,
}

impl BudgetCrossing {
    /// The crossing of a load that stayed inside every limit.
    pub fn none(budget: &LoadBudget, report: &LoadReport) -> BudgetCrossing {
        BudgetCrossing {
            limit: "none".to_string(),
            observed: report
                .provider_files
                .max(report.provider_dirs)
                .max(report.provider_dir_pages),
            budget: budget
                .max_files
                .max(budget.max_dirs)
                .max(budget.max_dir_pages),
            truncated: report.truncated,
        }
    }

    /// Whether some declared limit was crossed.
    pub fn exceeded(&self) -> bool {
        self.limit != "none"
    }
}

/// The first declared limit a load's report crossed, in the order a report
/// names them: files, directories, directory pages, rounds.
///
/// A limit is "crossed" when the load reported truncation **and** the observed
/// provider count reached it; the loader refuses one read past the count, so a
/// truncated load at `provider_files == max_files` is the 4097th read being
/// refused. `max_dirs` bounds the distinct listings (`provider_dirs`) and
/// `max_dir_pages` the provider pages those listings cost
/// (`provider_dir_pages`), so each declared cap is compared with its own unit.
pub fn first_crossing(budget: &LoadBudget, report: &LoadReport) -> BudgetCrossing {
    let candidates = [
        ("max_files", report.provider_files, budget.max_files),
        (
            "max_dir_pages",
            report.provider_dir_pages,
            budget.max_dir_pages,
        ),
        ("max_dirs", report.provider_dirs, budget.max_dirs),
        ("max_rounds", report.rounds, budget.max_rounds),
    ];
    for (limit, observed, declared) in candidates {
        if report.truncated && declared > 0 && observed >= declared {
            return BudgetCrossing {
                limit: limit.to_string(),
                observed,
                budget: declared,
                truncated: report.truncated,
            };
        }
    }
    if report.truncated {
        // No declared count was reached: the provider itself reported a
        // directory page it could not continue ( one genuinely
        // unrecoverable page), which no budget number describes.
        return BudgetCrossing {
            limit: "dir_page_truncated".to_string(),
            observed: report.dirs,
            budget: budget.max_dir_entries,
            truncated: true,
        };
    }
    BudgetCrossing::none(budget, report)
}

// -------------------------------------------------------------------- report

/// One candidate-cap crossing an oracle row observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateCapCrossing {
    /// The completion kind whose answer hit a cap.
    pub kind: CompletionKind,
    /// The placement.
    pub placement: Placement,
    /// The marker that was looked for.
    pub marker: String,
    /// Whether the candidate was still found.
    pub found: bool,
    /// The answer's item count.
    pub items: usize,
    /// The concrete completeness reason.
    pub reason: String,
}

/// The isolated memory window of exactly one completion request: one
/// `completion_outcome` call, opened after the fixture is built and preloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMemory {
    /// The completion source the request asked.
    pub kind: CompletionKind,
    /// The file-table (or SDK) placement of the probe.
    pub placement: Placement,
    /// The probe document, project-relative.
    pub document: PathBuf,
    /// Live bytes when this request's window opened: the request's own
    /// baseline, read after the previous request finished.
    pub open_bytes: u64,
    /// The allocator high-water mark inside this request's window.
    pub peak_bytes: u64,
    /// `peak_bytes - open_bytes`: this request's transient allocation. A
    /// constant cache left behind by an earlier probe raises `open_bytes`, not
    /// this delta.
    pub delta_bytes: u64,
}

/// The measured memory of one report.
///
/// The three quantities are never conflated: the steady heap after the preload
/// settled, the transient peak of **one completion request** (never a sweep),
/// and the operating system's RSS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryReport {
    /// Live bytes after the preload settled and before any completion request
    /// ran: the baseline every request window opens at or after.
    pub steady_bytes: u64,
    /// The absolute allocator high-water mark inside the **single** request
    /// whose transient delta ([`RequestMemory::delta_bytes`]) was largest.
    ///
    /// This is `requests[request_peak_index].peak_bytes`, not a sweep peak: it
    /// is the window of one `completion_outcome` call. With no probe in the
    /// corpus there is no request, and this equals [`steady_bytes`] with a zero
    /// delta.
    pub request_peak_bytes: u64,
    /// That request's transient delta: `request_peak_bytes` minus the opening
    /// baseline of its own window. Zero when the corpus plants no probe.
    pub request_peak_delta_bytes: u64,
    /// The position of that request in [`requests`](Self::requests), or `null`
    /// when the corpus plants no probe. Together with `requests` it is the
    /// identity (kind, placement, document) of the reported peak.
    pub request_peak_index: Option<usize>,
    /// Every probe's isolated window, in oracle/report order: one entry per
    /// probe, each around exactly one `completion_outcome` call.
    pub requests: Vec<RequestMemory>,
    /// Resident set size, when the platform reports one.
    pub rss_bytes: Option<u64>,
}

/// What the published input table holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReport {
    /// Files the file table published.
    pub published_files: usize,
    /// Text bytes of those files.
    pub published_text_bytes: u64,
    /// Directories the table published.
    pub published_dirs: usize,
    /// Paths published as absent.
    pub published_absences: usize,
    /// Bytes the workspace/import index retains.
    pub index_retained_bytes: u64,
    /// Bytes the parse cache accounts for.
    pub cache_accounted_bytes: u64,
    /// Parse-cache entries.
    pub cache_entries: usize,
    /// Parse-cache evictions.
    pub cache_evictions: usize,
}

/// Query recomputation counts, one row per [`QueryKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryStatReport {
    /// The query kind's name.
    pub kind: String,
    /// How many times it executed.
    pub executions: usize,
    /// How many times it was served a memo hit.
    pub hits: usize,
}

/// One layer's fixed machine-readable report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScaleReport {
    /// [`REPORT_SCHEMA`].
    pub schema: String,
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The layer label.
    pub layer: String,
    /// The corpus shape.
    pub spec: ScaleSpec,
    /// The corpus as written.
    pub summary: ScaleSummary,
    /// The preload's projection.
    pub load: LoadProjection,
    /// The first declared limit the preload crossed.
    pub crossing: BudgetCrossing,
    /// The published table's shape.
    pub tables: TableReport,
    /// The memory window.
    pub memory: MemoryReport,
    /// Milliseconds of the first completion sweep.
    pub first_completion_ms: f64,
    /// Milliseconds of the repeat completion sweep on the same snapshot.
    pub hot_completion_ms: f64,
    /// Provider reads the query phase performed (must be zero for the
    /// hermetic layers).
    pub query_provider_reads: usize,
    /// Recompute/hit counts per query kind.
    pub queries: Vec<QueryStatReport>,
    /// Every candidate-cap crossing the oracle observed.
    pub candidate_caps: Vec<CandidateCapCrossing>,
    /// The candidate-cap boundary observations: the answer must reach the
    /// production cap and report the list incomplete, never disguise it.
    pub caps: Vec<CapObservation>,
    /// The completeness readings of the layer.
    pub completeness: LayerCompleteness,
    /// Every oracle answer.
    pub oracle: Vec<OracleAnswer>,
}

/// The preload's projection into a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadProjection {
    /// Enumerated check targets.
    pub targets: usize,
    /// Inputs the load gathered.
    pub files: usize,
    /// Directory listings it gathered.
    pub dirs: usize,
    /// Text reads that reached the provider.
    pub provider_files: usize,
    /// Directory listings that reached the provider.
    pub provider_dirs: usize,
    /// Import-walk rounds.
    pub rounds: usize,
    /// Paths the walk needed but could not read.
    pub failures: usize,
    /// Paths the walk found absent.
    pub removed: usize,
    /// Whether the budget cut the walk short.
    pub truncated: bool,
    /// Whether the SDK ambient bootstrap is incomplete.
    pub ambient_incomplete: bool,
}

impl LoadProjection {
    /// Project one load report.
    pub fn of(load: &ProjectLoad) -> LoadProjection {
        let report = &load.report;
        LoadProjection {
            targets: load.targets.len(),
            files: report.files,
            dirs: report.dirs,
            provider_files: report.provider_files,
            provider_dirs: report.provider_dirs,
            rounds: report.rounds,
            failures: report.failures.len(),
            removed: report.removed.len(),
            truncated: report.truncated,
            ambient_incomplete: report.ambient_incomplete,
        }
    }
}

/// The project/SDK completeness readings of one layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerCompleteness {
    /// The project's input table is the whole enumerated target set.
    pub project_inputs_complete: bool,
    /// The SDK ambient bootstrap published everything it should.
    pub sdk_ambient_complete: bool,
    /// The import catalog's module list is the whole one.
    pub module_list_complete: bool,
    /// The import catalog's surfaces are the whole ones.
    pub catalog_complete: bool,
    /// Every catalog coverage gap, formatted.
    pub gaps: Vec<String>,
    /// The per-answer reasons, when an answer was incomplete.
    pub answer_reasons: Vec<String>,
}

/// Measure one layer: build it, run the oracle twice, and project everything
/// into a [`ScaleReport`].
///
/// Wall-clock fields are measured and **reported**, never asserted.
pub fn measure(layer: ScaleLayer) -> (ScaleFixture, ScaleReport) {
    measure_spec(layer.label(), layer.spec(), LoadBudget::default())
}

/// [`measure`] with an explicit label and spec, so a boundary corpus can be
/// reported with the same format.
pub fn measure_spec(
    label: &str,
    spec: ScaleSpec,
    budget: LoadBudget,
) -> (ScaleFixture, ScaleReport) {
    measure_with_fault(label, spec, budget, None)
}

/// [`measure_spec`] with a failure-path fault injected before the preload.
///
/// # What the memory window covers
///
/// The corpus is generated, the project is preloaded and the steady reading is
/// taken **before any window opens**. Then, for the `first` answers, every probe
/// runs inside its own [`metrics::measure_window_with_baseline`] call, so each
/// [`RequestMemory`] is the transient of exactly one `completion_outcome`. The
/// repeated `hot` sweep that backs the determinism assertion runs **outside**
/// every window; it is a correctness scan, never a measurement.
pub fn measure_with_fault(
    label: &str,
    spec: ScaleSpec,
    budget: LoadBudget,
    fault: Option<Fault>,
) -> (ScaleFixture, ScaleReport) {
    let fixture = ScaleFixture::with_budget_and_fault(spec, budget, fault);
    let snapshot = fixture.snapshot();
    // The steady reading is taken before the first window opens, so
    // `steady_bytes` is the baseline of the request measurement, not a value the
    // measurement itself produced.
    let steady_bytes = metrics::live_bytes();

    // One isolated window per probe: the window opens immediately before this
    // probe's single `completion_outcome` call and closes when it returns, so
    // `delta_bytes` is a single request's transient. Any constant allocation an
    // earlier probe left behind raises this window's `open_bytes` instead of its
    // delta.
    let probes = fixture.corpus.probes();
    let mut first = Vec::with_capacity(probes.len());
    let mut requests = Vec::with_capacity(probes.len());
    let started = Instant::now();
    for probe in probes {
        let (answer, open_bytes, peak_bytes) =
            metrics::measure_window_with_baseline(|| fixture.answer(&snapshot, probe));
        first.push(answer);
        requests.push(RequestMemory {
            kind: probe.kind,
            placement: probe.placement,
            document: probe.document.clone(),
            open_bytes,
            peak_bytes,
            delta_bytes: peak_bytes.saturating_sub(open_bytes),
        });
    }
    let first_completion_ms = started.elapsed().as_secs_f64() * 1000.0;

    // The reported peak is the absolute high-water mark of the one request whose
    // transient delta was largest, with that request's identity. A corpus that
    // plants no probe has no request: the peak is the steady reading with a zero
    // delta and no index.
    let (request_peak_index, request_peak_bytes, request_peak_delta_bytes) = requests
        .iter()
        .enumerate()
        .max_by_key(|(_, request)| request.delta_bytes)
        .map(|(index, request)| (Some(index), request.peak_bytes, request.delta_bytes))
        .unwrap_or((None, steady_bytes, 0));

    // The full correctness sweep is outside every window: it backs the
    // determinism assertion and never contributes to a reported memory field.
    let started = Instant::now();
    let hot = fixture.oracle(&snapshot);
    let hot_completion_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        first, hot,
        "a repeated completion sweep on one frozen snapshot must answer identically \
         (same candidates, same order, same reasons)"
    );

    let query_provider_reads = snapshot.provider_reads();
    let catalog = snapshot.import_catalog();
    let coverage = catalog.coverage();
    let parse_cache = snapshot.parse_cache();
    let published = crate::replay::published_files(&snapshot);
    let published_text_bytes: u64 = published
        .iter()
        .filter_map(|(file_id, _)| snapshot.text(*file_id))
        .map(|text| text.len() as u64)
        .sum();
    let queries = QueryKind::ALL
        .iter()
        .map(|kind| {
            let stat = snapshot.query_stat(*kind);
            QueryStatReport {
                kind: format!("{kind:?}"),
                executions: stat.executions,
                hits: stat.hits,
            }
        })
        .collect();
    let answer_reasons: Vec<String> = first
        .iter()
        .filter(|answer| !answer.complete)
        .map(|answer| {
            format!(
                "{}/{}: {}",
                answer.kind.label(),
                placement_label(answer.placement),
                answer.completeness_reason
            )
        })
        .collect();
    let candidate_caps: Vec<CandidateCapCrossing> = first
        .iter()
        .filter(|answer| answer.completeness_reason.contains("ResultCapReached"))
        .map(|answer| CandidateCapCrossing {
            kind: answer.kind,
            placement: answer.placement,
            marker: answer.marker.clone(),
            found: answer.found,
            items: answer.items,
            reason: answer.completeness_reason.clone(),
        })
        .collect();

    let report = ScaleReport {
        schema: REPORT_SCHEMA.to_string(),
        version: REPORT_VERSION,
        layer: label.to_string(),
        spec,
        summary: fixture.summary,
        load: LoadProjection::of(&fixture.load),
        crossing: first_crossing(&budget, &fixture.load.report),
        tables: TableReport {
            published_files: published.len(),
            published_text_bytes,
            published_dirs: snapshot.inputs().dir_count(),
            published_absences: snapshot.inputs().absent_count(),
            index_retained_bytes: catalog.stats().retained_bytes as u64,
            cache_accounted_bytes: parse_cache.resident_bytes() as u64,
            cache_entries: parse_cache.len(),
            cache_evictions: parse_cache.evictions(),
        },
        memory: MemoryReport {
            steady_bytes,
            request_peak_bytes,
            request_peak_delta_bytes,
            request_peak_index,
            requests,
            rss_bytes: metrics::rss_bytes(),
        },
        first_completion_ms,
        hot_completion_ms,
        query_provider_reads,
        queries,
        candidate_caps,
        caps: fixture.cap_observations(&snapshot),
        completeness: LayerCompleteness {
            project_inputs_complete: snapshot.project_inputs_complete(),
            sdk_ambient_complete: snapshot.sdk_ambient_complete(),
            module_list_complete: coverage.module_list_complete,
            catalog_complete: coverage.complete,
            gaps: coverage.gaps.iter().map(|gap| format!("{gap:?}")).collect(),
            answer_reasons,
        },
        oracle: first,
    };
    (fixture, report)
}

impl ScaleReport {
    /// The report as stable JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a ScaleReport serializes")
    }

    /// Parse a report back, checking the schema and version a consumer keys on.
    pub fn from_json(text: &str) -> Result<ScaleReport, String> {
        let report: ScaleReport =
            serde_json::from_str(text).map_err(|error| format!("invalid report JSON: {error}"))?;
        if report.schema != REPORT_SCHEMA {
            return Err(format!(
                "unexpected report schema {:?}; this consumer reads {REPORT_SCHEMA:?}",
                report.schema
            ));
        }
        if report.version != REPORT_VERSION {
            return Err(format!(
                "unexpected report version {}; this consumer reads {REPORT_VERSION}",
                report.version
            ));
        }
        Ok(report)
    }

    /// The layer's verdict differences against a baseline report.
    pub fn divergences(&self, baseline: &ScaleReport) -> Vec<OracleDivergence> {
        divergences_between(&self.oracle, &baseline.oracle)
    }
}
