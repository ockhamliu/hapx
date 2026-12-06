//! Host lifecycle for the persistent public-surface index.
//!
//! [`SurfaceIndex`] is the generation delivered; this module is the
//! **host-owned** decision of when a session loads one and what it does when
//! the store cannot be trusted. It adds no second schema and no second symbol
//! truth: every generation is still produced by [`SurfaceIndex::build`] or
//! [`SurfaceIndex::rebuild`], and every load still goes through
//! [`SurfaceIndex::load`]'s full validation.
//!
//! # The three outcomes of one observation
//!
//! One observation is one project publication. The wrapper answers exactly one
//! of:
//!
//! * **warm** — the store holds a generation whose identity matches the
//!   snapshot, so it is loaded, validated and kept. Nothing is written.
//! * **rebuilt** — no usable generation exists (missing, corrupt, stale,
//!   unreadable). The wrapper discards the failure's evidence into
//!   [`PersistentIndexStats`] and rebuilds from source through the one assembly
//!   path, then publishes atomically. A failed load is **never** answered from
//!   a partially trusted file.
//! * **updated** — a generation is already held and the snapshot moved. The
//!   incremental rebuild reuses every unchanged file row and shard, then
//!   publishes the replacement. This is what keeps a reloaded session's index
//!   from describing the previous revision.
//!
//! # Why this is not on a query path
//!
//! Observations run on the state-owner thread after a project build publishes,
//! never inside a request's compute. The wrapper performs no read while a query
//! is being answered; the only consumer of [`PersistentIndexStats`] is the
//! runtime-statistics contract's own snapshot.
//!
//! # The third slice: the occurrence posting
//!
//! After every observation the wrapper also folds the held generation's rows
//! into an [`OccurrencePosting`](super::posting::OccurrencePosting) and pairs it
//! with the snapshot revision it was observed at ([`PostingSnapshot`]). The
//! request table captures an [`Arc`](std::sync::Arc) of the slot, and
//! `textDocument/references` / `textDocument/rename` read it only when the
//! captured snapshot's revision matches — so a posting can never answer for
//! another generation. The fold reads decoded rows only and runs here, on the
//! state owner, never inside a request's compute.
//!
//! The generation's identity is structural and deliberately excludes file
//! content, so a store written by an earlier process may describe older text.
//! Because the posting is **clause text**, a warm generation's posting is
//! published only after [`SurfaceIndex::project_contents_match`] proves every
//! project/package module still hashes to the recorded content; otherwise the
//! observation publishes no posting and the request path falls back to the live
//! enumeration. A rebuild or incremental update verifies its files itself, so
//! its posting is published directly.
//!
//! What is deliberately **not** a query input is still the public-surface
//! catalog itself: completion and diagnostics keep answering from the live
//! catalog. The posting is the one consumer 's third slice wires, and it is
//! keyed by the declaration identity the rows already carry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::dependencies::InputMove;
use crate::analysis::query::ParseKey;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::{LoaderIo, SourceRootId};
use crate::project::model::ProjectModel;
use crate::resolution::sdk::SdkModel;
use crate::syntax::ParseConfig;
use crate::text::{Document, LanguageKind};

use super::identity::IndexIdentity;
use super::persistent::{CancelFlag, IndexBuild, SurfaceIndex};
use super::posting::OccurrencePosting;
use super::shard::FileRow;

/// The input state a generation's posting was proven against.
///
/// `observed_epoch` is the snapshot's captured dependency epoch at the
/// observation. The generation's rows describe the snapshot's frozen inputs, so
/// a later request may reuse them exactly when the host recorded **no path
/// move** after that epoch: the move log is asked for the set, and the posting's
/// own dependency record turns it into the modules a move invalidates. A
/// generation without this proof (a synthetic fixture, a snapshot with no
/// dependency index) can only be used at its exact revision.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PostingProof {
    /// The dependency epoch the observed snapshot was captured at.
    observed_epoch: u64,
}

/// One generation's occurrence posting together with the snapshot revision it
/// was derived from.
///
/// The revision is the guard that keeps a consumer from answering a query about
/// one snapshot from a posting another snapshot produced: a worker compares the
/// captured snapshot's `revision` with this value and, on a mismatch, asks
/// [`adjusted_for`](Self::adjusted_for) for the overlay-adjusted view. That view
/// reuses the generation only when the host's move log proves the inputs it was
/// derived from did not move; every unprovable case answers `None` and the
/// consumer keeps the historical live enumeration.
#[derive(Debug, Clone)]
pub struct PostingSnapshot {
    posting: Arc<OccurrencePosting>,
    revision: u64,
    proof: Option<PostingProof>,
}

impl PostingSnapshot {
    /// Pair a generation's posting with the snapshot revision it was observed
    /// at, **without** a reuse proof: only that exact revision reads it.
    ///
    /// The dispatcher's revision-guard tests construct this shape; the host uses
    /// [`observed`](Self::observed), which also records the epoch its proof is
    /// asked against.
    #[cfg(test)]
    pub(crate) fn new(posting: Arc<OccurrencePosting>, revision: u64) -> PostingSnapshot {
        PostingSnapshot {
            posting,
            revision,
            proof: None,
        }
    }

    /// Pair a generation's posting with the snapshot it was observed from.
    ///
    /// The snapshot must carry the host's dependency index; a synthetic
    /// snapshot without one produces no proof, so the generation can only
    /// answer its exact revision.
    pub(crate) fn observed(
        posting: Arc<OccurrencePosting>,
        snapshot: &AnalysisSnapshot,
    ) -> PostingSnapshot {
        PostingSnapshot {
            posting,
            revision: snapshot.revision,
            proof: snapshot
                .dependency_epoch()
                .map(|observed_epoch| PostingProof { observed_epoch }),
        }
    }

    /// Re-pair an already proven generation with a snapshot whose observation
    /// re-proved every row (the no-dirty incremental path).
    ///
    /// The generation did not change, so the new snapshot is now the input
    /// state its rows describe: the observation epoch moves with it. Keeping
    /// the old epoch would make every request after this snapshot look like a
    /// move it must fall back on.
    pub(crate) fn reproven(&self, snapshot: &AnalysisSnapshot) -> PostingSnapshot {
        PostingSnapshot {
            posting: Arc::clone(&self.posting),
            revision: snapshot.revision,
            proof: snapshot
                .dependency_epoch()
                .map(|observed_epoch| PostingProof { observed_epoch }),
        }
    }

    /// The generation's posting.
    pub fn posting(&self) -> &OccurrencePosting {
        &self.posting
    }

    /// The snapshot revision the generation was observed at.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The posting view to answer a snapshot captured **after** the observation
    /// with, or `None` when the generation cannot be proven to describe it.
    ///
    /// The proof is the host's move record: `moves_since(observed_epoch)` names
    /// every path that moved after the generation's inputs were frozen, and the
    /// posting's dependency record names the modules those moves invalidate. An
    /// unknown epoch, an unprovable move set, a structural change (project, SDK,
    /// configuration) or a captured snapshot **older** than the observation all
    /// answer `None`: the caller must use the live enumeration, never a stale
    /// row.
    ///
    /// With no move at all the generation is exact for the captured snapshot and
    /// the base posting is returned unchanged — this is the "revision moved, but
    /// nothing the posting reads did" fast path (`didOpen` of an unchanged
    /// document, a publication that only moved the project-generation counter).
    pub fn adjusted_for(&self, snapshot: &AnalysisSnapshot) -> Option<OccurrencePosting> {
        let proof = self.proof.as_ref()?;
        let captured = snapshot.dependency_epoch()?;
        // A captured snapshot older than the observation describes older text
        // than the generation's rows: only the live enumeration is exact.
        if captured < proof.observed_epoch {
            return None;
        }
        // A structural move (project, SDK, configuration, completeness) can
        // change a row's meaning without naming a path.
        if snapshot.structural_epoch() > proof.observed_epoch {
            return None;
        }
        let moves = snapshot.moves_since(proof.observed_epoch)?;
        let mut moved: BTreeSet<PathBuf> = BTreeSet::new();
        for moved_input in moves {
            match moved_input {
                InputMove::Path(path) => {
                    moved.insert(path);
                }
                // A structural move inside the proven window is the same
                // unprovable case as the structural epoch above, and refusing
                // it here keeps the move set a pure path set.
                InputMove::Structural => return None,
            }
        }
        if moved.is_empty() {
            return Some(self.posting.as_ref().clone());
        }
        let stale = self.posting.invalidation(&moved);
        let mut residue: Vec<PathBuf> = Vec::new();
        for module in &stale {
            if snapshot.knows_path(module) {
                residue.push(module.clone());
            }
        }
        for path in &moved {
            if !stale.contains(path) && snapshot.knows_path(path) {
                residue.push(path.clone());
            }
        }
        residue.sort();
        residue.dedup();
        if stale.is_empty() && residue.is_empty() {
            // Every moved path left the table and invalidated no module: the
            // generation still describes every file the captured snapshot's
            // live enumeration would read.
            return Some(self.posting.as_ref().clone());
        }
        Some(self.posting.adjusted(stale, residue))
    }
}

/// What one [`PersistentIndex::observe`] did.
///
/// The counts in [`PersistentIndexStats`] are the durable half of this value;
/// the enum exists so a caller (and a test) can name the transition without
/// inferring it from several counters at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexRefresh {
    /// A validated generation was loaded from the store.
    Warm,
    /// No usable generation existed and one was rebuilt from source.
    Rebuilt,
    /// A held generation was incrementally updated and republished.
    Updated,
}

/// The host-visible shape of the index, for the runtime-statistics contract.
///
/// Every field is a copy of the generation's own O(1) accessors, read after the
/// observation that produced it. The wrapper keeps no second copy of a row:
/// `files`, `modules`, `declarations`, `members` and `heritage_edges` are the
/// generation's `IndexStats`, and the byte figures are its mapped length,
/// shard bytes and resident prefix-index estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersistentIndexStats {
    /// Whether a generation is held now.
    pub available: bool,
    /// How many observations loaded a validated generation.
    pub warm_hits: usize,
    /// How many observations rebuilt from source because no usable generation
    /// existed.
    pub rebuilds: usize,
    /// How many observations incrementally updated a held generation.
    pub updates: usize,
    /// How many loads were refused, by any [`IndexUnusable`] shape.
    ///
    /// Every refusal is followed by a rebuild; this count is the evidence that
    /// the load failed rather than silently falling back.
    ///
    /// [`IndexUnusable`]: super::persistent::IndexUnusable
    pub unusable: usize,
    /// How many rebuilds could not be published (the in-memory generation still
    /// answers, only persistence was refused).
    pub publish_failures: usize,
    /// The last refusal or publication failure, for a human reading a report.
    pub last_failure: Option<String>,
    /// Indexed files.
    pub files: usize,
    /// Indexed modules.
    pub modules: usize,
    /// Published declarations.
    pub declarations: usize,
    /// Published public members.
    pub members: usize,
    /// Heritage relations.
    pub heritage_edges: usize,
    /// Shard buckets.
    pub shards: usize,
    /// Bytes of shard files the generation records.
    pub shard_bytes: u64,
    /// Bytes the generation maps back from its store (0 for a fresh build).
    pub mapped_bytes: u64,
    /// The resident prefix/owner index's own byte estimate.
    pub resident_bytes: usize,
    /// SDK declaration inputs the held generation read **and** the parse cache
    /// still holds.
    ///
    /// This is the attribution the index section was missing. The generation's
    /// file rows name every input its assembly read; the ones the SDK owns
    /// ([`SdkModel::owns_declaration_file`]) are the declaration surface the
    /// index caused the session to parse. A declaration whose entry has since
    /// been evicted is not counted: the field is about what the cache retains
    /// now, not what was parsed once.
    ///
    /// [`SdkModel::owns_declaration_file`]: crate::resolution::sdk::SdkModel::owns_declaration_file
    pub sdk_declaration_inputs: usize,
    /// Accounted parse-cache bytes those inputs occupy.
    ///
    /// The cache's own structural estimate ([`accounted_bytes_of`]) summed over
    /// the declaration entries, so it is an **estimate** in the same sense
    /// `parse_cache.accounted_bytes` is: a per-entry estimate, not an allocator
    /// reading. It is the number that explains a steady-state RSS step: on the
    /// measured real project, the index's steady state is +107.4 MB while the
    /// index's own `resident_bytes` is 0.53 MB and its `shard_bytes` is about
    /// 7 MB (7,015,050 B ≈ 7.02 MB in this checkout's run; 's S3 recorded
    /// 7.71 MB) — because this is where the cost lives.
    ///
    /// [`accounted_bytes_of`]: crate::analysis::query::accounted_bytes_of
    pub index_parse_bytes: usize,
}

/// The content-digest cache one persistent index keeps across observations
///
/// `SurfaceIndex`'s [`FileRow`] already holds every file's content digest; this
/// cache adds the **key** the rebuild needs to trust it without hashing again:
/// the input revision the digest was taken at. Only the revision is kept (8 B
/// per path), never the text — `files` holds ~140 MB of text on the measured
/// project, and retaining it to cache 32 B digests would trade the win for a
/// memory regression.
///
/// The cache is **session-scoped**. `AnalysisSnapshot` does not hand out its
/// `Arc<Inputs>`, so the token is the host's loader handle: every snapshot of
/// one host shares that `Arc`, and holding it keeps the allocation alive so a
/// second host cannot alias it by address reuse. A token mismatch clears the
/// map, which keeps revision numbers — per-store, and therefore only
/// meaningful inside one store — from being compared across stores.
#[derive(Debug, Default)]
struct ContentDigestCache {
    session: Option<Arc<dyn LoaderIo>>,
    revisions: BTreeMap<PathBuf, u64>,
}

impl ContentDigestCache {
    /// Take this observation's revisions, clearing them when `snapshot` comes
    /// from a different host than the map was built for.
    fn take(&mut self, snapshot: &AnalysisSnapshot) -> BTreeMap<PathBuf, u64> {
        let same_session = self
            .session
            .as_ref()
            .is_some_and(|session| Arc::ptr_eq(session, snapshot.loader_io()));
        if same_session {
            return std::mem::take(&mut self.revisions);
        }
        self.session = Some(snapshot.loader_io().clone());
        self.revisions.clear();
        BTreeMap::new()
    }

    /// Put a map taken by [`take`](Self::take) back unchanged, for an
    /// observation that re-proved every revision rather than recomputing any.
    fn restore(&mut self, revisions: BTreeMap<PathBuf, u64>) {
        self.revisions = revisions;
    }

    /// Record the revision each held row's digest was taken at, after an
    /// observation whose rows this snapshot verified.
    ///
    /// A path with an open overlay is skipped: its row's digest is the buffer's
    /// text, which no input revision describes. It therefore never becomes a
    /// cache key, and a later close of that buffer cannot reuse the overlay's
    /// digest for the disk text.
    fn record(&mut self, snapshot: &AnalysisSnapshot, rows: &BTreeMap<PathBuf, FileRow>) {
        let mut revisions = BTreeMap::new();
        for path in rows.keys() {
            if snapshot.document_by_path(path).is_some() {
                continue;
            }
            if let Some(revision) = snapshot.input_revision(path) {
                revisions.insert(path.clone(), revision);
            }
        }
        self.revisions = revisions;
    }
}

/// One known path's source-root binding, as compared by the observation
/// witness.
type RootBinding = (PathBuf, Option<SourceRootId>);

/// One `(source root, language)` pair's parse configuration, as compared by
/// the observation witness. The language is stored as its rank so the list is
/// ordered and compares element for element.
type ConfigBinding = ((Option<SourceRootId>, u8), ParseConfig);

/// The snapshot state the held generation was produced from.
///
/// When the next observation presents the same state, the generation it would
/// build is the one already held: an untouched input store (its transaction
/// revision is the O(1) witness), the same project, a value-equal SDK model and
/// the same open documents. The witnesses are deliberately **values**, not the
/// snapshot revision: a project reload publishes a new snapshot revision while
/// moving none of the inputs the index reads.
#[derive(Debug)]
struct ObservationWitness {
    /// [`Inputs::revision`](crate::base_db::Inputs::revision): the store's
    /// transaction counter, which moves only when a transaction changed
    /// something. A file's own revision can stay put while the table changes
    /// elsewhere, so the store-level counter is the witness.
    inputs_revision: u64,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    documents: Vec<Arc<Document>>,
    /// Every known path's source-root binding, sorted by path.
    ///
    /// [`config_witness`] alone enumerates which `(source root, language)`
    /// pairs *exist*, not which path belongs to which root. The two roots can
    /// keep the same pair set while one published file moves between them, and
    /// [`AnalysisHost::set_file_source_root`] performs exactly that move
    /// without touching the input revision (which is why the project, SDK and
    /// document witnesses do not see it). The binding is therefore part of the
    /// witness: a rebind is a real change and must miss so the observation
    /// rebuilds under the file's new config instead of reusing the old row.
    ///
    /// [`AnalysisHost::set_file_source_root`]: crate::analysis::host::AnalysisHost::set_file_source_root
    roots: Vec<RootBinding>,
    /// One parse configuration per `(source root, language)` the project
    /// knows. [`AnalysisSnapshot::parse_config_for_path`] is a function of
    /// exactly that pair, so comparing these covers the identity's `config`
    /// component — which a source-root move changes while moving no input
    /// revision. The language is stored as its rank so the list is ordered and
    /// the two lists compare element for element.
    configs: Vec<ConfigBinding>,
}

impl ObservationWitness {
    fn of(snapshot: &AnalysisSnapshot) -> ObservationWitness {
        let (roots, configs) = config_witness(snapshot);
        ObservationWitness {
            inputs_revision: snapshot.inputs().revision(),
            project: snapshot.project.clone(),
            sdk: snapshot.sdk.clone(),
            documents: snapshot.documents(),
            roots,
            configs,
        }
    }

    /// Whether `snapshot` moves nothing this witness covers.
    ///
    /// The project is compared by pointer: [`AnalysisHost::set_project`] keeps
    /// the existing `Arc` when the discovered project is equal, so a moved
    /// pointer can only mean a project this witness did not see. The SDK has no
    /// such identity shortcut — a reload always builds a new model — so it is
    /// compared by value ([`SdkModel`]'s equality ignores its lifecycle
    /// account). Documents are compared by their frozen `Arc`: an open buffer's
    /// text and version live in it, so any edit replaces it.
    ///
    /// [`AnalysisHost::set_project`]: crate::analysis::host::AnalysisHost::set_project
    fn matches(&self, snapshot: &AnalysisSnapshot) -> bool {
        if self.inputs_revision != snapshot.inputs().revision()
            || !Arc::ptr_eq(&self.project, &snapshot.project)
            || *self.sdk != *snapshot.sdk
        {
            return false;
        }
        let documents = snapshot.documents();
        if documents.len() != self.documents.len()
            || !documents
                .iter()
                .zip(&self.documents)
                .all(|(current, observed)| Arc::ptr_eq(current, observed))
        {
            return false;
        }
        let (roots, configs) = config_witness(snapshot);
        roots == self.roots && configs == self.configs
    }
}

/// The per-path ownership and per-pair parse configuration of a snapshot,
/// read in one walk over its known paths.
///
/// The first list is what makes a **path** moving between two source roots a
/// miss even when both pairs remain present. The second list is the identity's
/// whole `config` component: [`AnalysisSnapshot::parse_config_for_path`]
/// derives a path's config from its language and its source root's config
/// alone, so comparing one config per pair covers a root's config move without
/// formatting a config per path. The first path of each pair supplies that
/// config; the rest of the project is coverage only, and the walk is O(known
/// paths) lookups.
fn config_witness(snapshot: &AnalysisSnapshot) -> (Vec<RootBinding>, Vec<ConfigBinding>) {
    let mut configs: BTreeMap<(Option<SourceRootId>, u8), ParseConfig> = BTreeMap::new();
    let mut roots = Vec::new();
    for path in snapshot.known_paths() {
        let root = snapshot.source_root_for_path(&path);
        roots.push((path.clone(), root));
        let Some(language) = snapshot.language_for_path(&path) else {
            continue;
        };
        let key = (root, language_rank(language));
        if configs.contains_key(&key) {
            continue;
        }
        if let Some(config) = snapshot.parse_config_for_path(&path) {
            configs.insert(key, config);
        }
    }
    (roots, configs.into_iter().collect())
}

/// A stable order for [`LanguageKind`]'s variants inside the witness key.
///
/// The enum has no `Ord` of its own and the witness only needs *a* total order
/// shared by the two lists it compares, so the rank is local to this module.
fn language_rank(language: LanguageKind) -> u8 {
    match language {
        LanguageKind::ArkTs => 0,
        LanguageKind::TypeScript => 1,
        LanguageKind::JavaScript => 2,
        LanguageKind::DeclarationArkTs => 3,
        LanguageKind::DeclarationTypeScript => 4,
    }
}

/// A session's persistent surface index and the store it belongs to.
///
/// Construction performs no IO: creating a session with the switch on opens
/// nothing until the first project publication, and a session with the switch
/// off never constructs this value at all.
#[derive(Debug)]
pub struct PersistentIndex {
    root: PathBuf,
    current: Option<SurfaceIndex>,
    /// The current generation's occurrence posting, paired with the revision it
    /// was observed at. `None` until a generation is held; rebuilt whenever the
    /// generation changes, so a consumer never reads a posting of a superseded
    /// row set.
    posting: Option<PostingSnapshot>,
    stats: PersistentIndexStats,
    #[cfg(debug_assertions)]
    observation_work: serde_json::Map<String, serde_json::Value>,
    /// The input revisions behind the held generation's content digests
    /// empty after a warm load, whose digests came from another
    /// process.
    digest_cache: ContentDigestCache,
    /// Whether `current` is known to be the generation the store under `root`
    /// holds. A successful load or publication sets it; a failed publication
    /// clears it. It lets an unchanged observation skip a publication whose
    /// bytes are already there instead of paying a full store validation
    store_holds_current: bool,
    /// The state the held generation was observed from, when that observation
    /// verified its rows; `None` after a warm load and a cancelled rebuild.
    witness: Option<ObservationWitness>,
    /// Accounted bytes per resident SDK declaration parse, keyed by the parse
    /// key that produced them.
    ///
    /// [`refresh_parse_attribution`](Self::refresh_parse_attribution) walks
    /// every SDK row's parse tree on each observation; the walk is pure in the
    /// parse key, so an unchanged key reuses its figure. The cache holds the
    /// key (an `Arc` shared with the parse cache's own entry), never the parse
    /// or its text: an evicted entry drops its tree as before.
    attribution: BTreeMap<PathBuf, (Arc<ParseKey>, usize)>,
}

impl PersistentIndex {
    /// A wrapper over the store below `root`.
    pub fn new(root: PathBuf) -> PersistentIndex {
        PersistentIndex {
            root,
            current: None,
            posting: None,
            stats: PersistentIndexStats::default(),
            #[cfg(debug_assertions)]
            observation_work: serde_json::Map::new(),
            digest_cache: ContentDigestCache::default(),
            store_holds_current: false,
            witness: None,
            attribution: BTreeMap::new(),
        }
    }

    /// The store directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The generation held now, if any.
    pub fn index(&self) -> Option<&SurfaceIndex> {
        self.current.as_ref()
    }

    /// The held generation's occurrence posting and the revision it belongs to.
    pub fn posting(&self) -> Option<&PostingSnapshot> {
        self.posting.as_ref()
    }

    /// The current shape, for the runtime-statistics document.
    pub fn stats(&self) -> PersistentIndexStats {
        self.stats.clone()
    }

    #[cfg(debug_assertions)]
    pub(crate) fn observation_work(&self) -> serde_json::Value {
        serde_json::Value::Object(self.observation_work.clone())
    }

    #[cfg(debug_assertions)]
    fn record_observation_stage(&mut self, name: &str, started: std::time::Instant) {
        let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.observation_work.insert(name.to_owned(), micros.into());
    }

    /// Observe one published snapshot.
    ///
    /// The state owner calls this once per terminal project publication. A
    /// repeated observation of an unchanged snapshot is still a valid call, but
    /// it **does not re-hash** a file whose published input revision has not
    /// moved: the previous generation's `FileRow::content` is that text's
    /// digest already, and the revision proves the text is the same one
    /// It then reuses every row, the query index and the recorded
    /// stats without re-encoding a single shard (see `SurfaceIndex::rebuild`'s
    /// no-dirty path). A path with an open overlay is always hashed: its
    /// effective text is the buffer, which no input revision describes.
    pub fn observe(&mut self, snapshot: &AnalysisSnapshot) -> IndexRefresh {
        #[cfg(debug_assertions)]
        self.observation_work.clear();
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        // The witnesses say this snapshot moves nothing the held generation
        // reads. Its identity is therefore still current, and the rebuild will
        // prove it through the digest cache; see `observe_generation` and
        // `rebuild`.
        let unchanged = self
            .witness
            .as_ref()
            .is_some_and(|witness| witness.matches(snapshot));
        // The cache's revisions belong to one input store and one host; take
        // them before the rebuild borrows the index mutably.
        let revisions = self.digest_cache.take(snapshot);
        #[cfg(debug_assertions)]
        self.record_observation_stage("witness_us", started);
        let (refresh, rows_current, generation_unchanged) =
            self.observe_generation(snapshot, &revisions, unchanged);
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        if rows_current {
            // An unchanged observation re-proved the same revisions, so the map
            // taken above is already the map this snapshot needs: put it back
            // instead of walking every row to rebuild it.
            if unchanged && generation_unchanged {
                self.digest_cache.restore(revisions);
            } else if let Some(index) = self.current.as_ref() {
                self.digest_cache.record(snapshot, index.file_rows());
            }
            // A matching witness still describes this snapshot value for
            // value, so its (already computed) config list is reused rather
            // than rebuilt.
            if !unchanged || !generation_unchanged {
                self.witness = Some(ObservationWitness::of(snapshot));
            }
        } else {
            // A warm generation's rows were hashed by another process, and a
            // cancelled rebuild verified nothing: neither may seed the cache.
            self.digest_cache.revisions.clear();
            self.witness = None;
        }
        self.refresh_parse_attribution(snapshot);
        #[cfg(debug_assertions)]
        self.record_observation_stage("attribution_us", started);
        refresh
    }

    /// One observation's generation work, split out so [`observe`](Self::observe)
    /// can measure the parse attribution afterwards.
    ///
    /// The last value says whether the held generation is the one this snapshot
    /// would build; [`observe`](Self::observe) keys the digest cache's reuse on
    /// it. The second says whether the held rows describe **this** snapshot: a
    /// warm load and a cancelled rebuild answer `false`, and the caller must
    /// not seed the digest cache from them.
    fn observe_generation(
        &mut self,
        snapshot: &AnalysisSnapshot,
        content_revisions: &BTreeMap<PathBuf, u64>,
        unchanged: bool,
    ) -> (IndexRefresh, bool, bool) {
        // One observation builds one identity: it names the store generation
        // this observation validates or writes, and it is threaded into the
        // rebuild so the incremental and cold paths never recompute it.
        //
        // An unchanged observation reuses the held generation's identity
        // instead: the witnesses prove the snapshot's SDK model, project and
        // input store are the ones that produced it, and the rebuild proves
        // every row's content and parse config is still the recorded one.
        // Rebuilding the digest is the expensive half of an observation
        // and the hint is corrected in `rebuild` if a row moved.
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        let identity = match (unchanged, self.current.as_ref()) {
            (true, Some(current)) => current.identity().clone(),
            _ => IndexIdentity::for_snapshot(snapshot),
        };
        #[cfg(debug_assertions)]
        self.record_observation_stage("identity_us", started);
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        match self.current.as_ref() {
            None => match SurfaceIndex::load(&self.root, &identity) {
                Ok(loaded) => {
                    #[cfg(debug_assertions)]
                    self.record_observation_stage("warm_load_us", started);
                    self.stats.warm_hits += 1;
                    self.current = Some(loaded);
                    self.store_holds_current = true;
                    self.refresh_stats();
                    // A store written by an earlier process may describe older
                    // file content (the identity is structural). The posting is
                    // clause text, so it is published only when the warm rows
                    // still hash to the snapshot's own project text; otherwise
                    // every query falls back to the live enumeration.
                    #[cfg(debug_assertions)]
                    let started = std::time::Instant::now();
                    let verified = self
                        .current
                        .as_ref()
                        .is_some_and(|index| index.project_contents_match(snapshot));
                    #[cfg(debug_assertions)]
                    self.record_observation_stage("warm_verify_us", started);
                    self.refresh_posting(snapshot, verified);
                    (IndexRefresh::Warm, false, false)
                }
                Err(error) => {
                    self.stats.unusable += 1;
                    self.stats.last_failure = Some(error.to_string());
                    self.rebuild(snapshot, None, identity, content_revisions, unchanged)
                }
            },
            Some(current) => {
                // `rebuild` itself falls back to a cold build when the
                // identity moved, so a moved SDK/config/project is handled by
                // the same exact path rather than by trusting old rows.
                let stays_current = current.identity().matches(&identity);
                let previous = if stays_current {
                    self.current.take()
                } else {
                    // The generation this flag describes is being dropped, so
                    // the claim goes with it: the store may still hold that
                    // generation, but it is no longer `current`. Keeping the
                    // flag would let an all-zero cold build skip its
                    // publication and leave the store without the generation
                    self.current = None;
                    self.store_holds_current = false;
                    None
                };
                self.rebuild(snapshot, previous, identity, content_revisions, unchanged)
            }
        }
    }

    fn rebuild(
        &mut self,
        snapshot: &AnalysisSnapshot,
        previous: Option<SurfaceIndex>,
        identity: IndexIdentity,
        content_revisions: &BTreeMap<PathBuf, u64>,
        identity_hint: bool,
    ) -> (IndexRefresh, bool, bool) {
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        let mut build = match SurfaceIndex::rebuild_with_identity_cached(
            snapshot,
            previous.as_ref(),
            identity,
            &CancelFlag::new(),
            Some(content_revisions),
            identity_hint,
        ) {
            Ok(build) => build,
            Err(_) => {
                // **Unreachable today, and defensive by design**: production
                // never passes a cancellation flag to `SurfaceIndex::rebuild`,
                // so this arm only runs if a future caller introduces one. The
                // `Err` semantics that *are* tested belong to
                // `SurfaceIndex::rebuild_with_cancel` (a cancelled build answers
                // `Cancelled` and publishes no generation). Keep the previous
                // generation rather than dropping it silently.
                self.stats.last_failure = Some("the index rebuild was cancelled".to_owned());
                self.current = previous;
                self.refresh_stats();
                // A cancelled build publishes **no posting**: the previous
                // generation and the posting derived from it stay paired with
                // the revision they were observed at. Re-deriving here would
                // pair rows of an earlier snapshot with *this* revision, which
                // is exactly the claim [`PostingSnapshot`]'s revision guard
                // exists to refuse; leaving it untouched makes the guard fall
                // back to the live enumeration instead.
                return (IndexRefresh::Rebuilt, false, false);
            }
        };
        #[cfg(debug_assertions)]
        {
            self.record_observation_stage("rebuild_us", started);
            self.observation_work.insert(
                "rebuild".to_owned(),
                serde_json::json!({
                    "cold": build.report.cold,
                    "reused_files": build.report.reused_files,
                    "reextracted_files": build.report.reextracted_files,
                    "dirty_files": build.report.dirty_files,
                    "assembled_modules": build.report.assembled_modules,
                    "rebuilt_shards": build.report.rebuilt_shards,
                    "full_fallback": build.report.full_fallback,
                }),
            );
        }
        let refresh = if previous.is_some() {
            self.stats.updates += 1;
            IndexRefresh::Updated
        } else {
            self.stats.rebuilds += 1;
            IndexRefresh::Rebuilt
        };
        // The no-dirty path is the only one that reports no dirty file, no
        // re-extracted file, no rebuilt shard and no assembly: every row, the
        // query index and the shard bytes are the previous generation's. What
        // the store holds is then already correct, and publishing would load
        // and hash every shard just to learn that (, the same "one
        // observation, one unit of work" rule as ). The
        // `store_holds_current` guard keeps a failed publication from being
        // mistaken for a present one.
        let generation_unchanged = !build.report.cold
            && build.report.dirty_files == 0
            && build.report.reextracted_files == 0
            && build.report.rebuilt_shards == 0
            && build.report.assembled_modules == 0
            && build.report.full_fallback.is_none();
        // A hinted identity is kept only when the clean rebuild proved every
        // row (content **and** parse config) unchanged. A moved row may have
        // moved the identity through a component the witnesses do not cover (a
        // source-root configuration), so the true identity is derived now,
        // before publication — its only consumer.
        if identity_hint && !generation_unchanged {
            build
                .index
                .set_identity(IndexIdentity::for_snapshot(snapshot));
        }
        if generation_unchanged && self.store_holds_current {
            self.current = Some(build.index);
        } else {
            #[cfg(debug_assertions)]
            let started = std::time::Instant::now();
            self.publish(build);
            #[cfg(debug_assertions)]
            self.record_observation_stage("store_publish_us", started);
        }
        self.refresh_stats();
        // The build verified every file it reused and re-lowered what moved, so
        // its rows are this snapshot's rows. An unchanged generation's posting
        // is the same value: re-pair it with this revision instead of folding
        // every row again.
        match self.posting.take() {
            Some(posting) if generation_unchanged => {
                self.posting = Some(posting.reproven(snapshot));
            }
            _ => self.refresh_posting(snapshot, true),
        }
        (refresh, true, generation_unchanged)
    }

    fn publish(&mut self, build: IndexBuild) {
        match build.index.publish(&self.root) {
            Ok(_) => {
                self.current = Some(build.index);
                self.store_holds_current = true;
            }
            Err(error) => {
                self.stats.publish_failures += 1;
                self.stats.last_failure = Some(error.reason);
                // The in-memory generation is still a valid index; only its
                // persistence was refused, and the report says so.
                self.current = Some(build.index);
                self.store_holds_current = false;
            }
        }
    }

    /// Re-derive the held generation's posting for `snapshot`, when `verified`
    /// proves the rows describe it.
    ///
    /// The fold reads decoded rows only; it is the observation's own work and
    /// never runs on a request path. A warm load that could not prove its file
    /// content current publishes **no** posting rather than a stale one: the
    /// absence is the fallback signal the request path already understands.
    ///
    /// The pairing records the snapshot's dependency epoch, which is the proof
    /// an overlay-affected request is judged against.
    fn refresh_posting(&mut self, snapshot: &AnalysisSnapshot, verified: bool) {
        if !verified {
            self.posting = None;
            return;
        }
        #[cfg(debug_assertions)]
        let started = std::time::Instant::now();
        self.posting = self
            .current
            .as_ref()
            .map(|index| PostingSnapshot::observed(Arc::new(index.occurrence_posting()), snapshot));
        #[cfg(debug_assertions)]
        self.record_observation_stage("posting_fold_us", started);
    }

    /// Re-derive the index's parse attribution from the held generation and the
    /// parse cache.
    ///
    /// Every input the generation read is one row. The SDK-owned declaration
    /// files among them are the ones the index's assembly caused to be parsed;
    /// the cache's own entry accounting answers what they retain. A row whose
    /// entry is no longer resident is skipped, so both fields are "resident
    /// now", not "parsed once". Nothing here parses: a miss is simply not
    /// charged.
    ///
    /// Cost: one row walk plus one cache lookup per SDK declaration row, run
    /// once per project publication on the state owner — never on a request
    /// path, and never while a query is being answered.
    fn refresh_parse_attribution(&mut self, snapshot: &AnalysisSnapshot) {
        let Some(index) = &self.current else {
            self.stats.sdk_declaration_inputs = 0;
            self.stats.index_parse_bytes = 0;
            self.attribution.clear();
            return;
        };
        let mut inputs = 0usize;
        let mut bytes = 0usize;
        let mut attribution = BTreeMap::new();
        for path in index.file_rows().keys() {
            if !snapshot.sdk.owns_declaration_file(path) {
                continue;
            }
            let Some(config) = snapshot.parse_config_for_path(path) else {
                continue;
            };
            let Some(file) = snapshot.parse_cache().most_recent_for(path, config) else {
                continue;
            };
            inputs += 1;
            // The walk is pure in the parse key: a resident entry with the same
            // key has the same accounted size. A re-parse (a new key) or a new
            // path is walked as before. This is what keeps an unchanged
            // observation from re-walking every SDK declaration's tree
            let accounted = match self.attribution.get(path) {
                Some((key, accounted)) if **key == *file.key => *accounted,
                _ => crate::analysis::query::accounted_bytes_of(&file.key, &file),
            };
            bytes = bytes.saturating_add(accounted);
            attribution.insert(path.clone(), (file.key.clone(), accounted));
        }
        self.attribution = attribution;
        self.stats.sdk_declaration_inputs = inputs;
        self.stats.index_parse_bytes = bytes;
    }

    fn refresh_stats(&mut self) {
        let Some(index) = &self.current else {
            self.stats.available = false;
            return;
        };
        let generation = index.stats();
        self.stats.available = true;
        self.stats.files = generation.files;
        self.stats.modules = generation.modules;
        self.stats.declarations = generation.declarations;
        self.stats.members = generation.members;
        self.stats.heritage_edges = generation.heritage_edges;
        self.stats.shards = generation.shards;
        self.stats.shard_bytes = generation.shard_bytes;
        self.stats.mapped_bytes = index.mapped_bytes();
        self.stats.resident_bytes = index.query_index_bytes();
    }
}
