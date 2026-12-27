//! Process-owned physical inputs and raw syntax. No bindings, local IDs,
//! filtered SDK surfaces, overlays or inference results enter this cache.
//!
//! Two identities are kept apart. A **path** slot caches the text
//! a provider version observed at one physical path, and its release follows
//! watcher invalidation. A **content** slot is keyed by the SHA-256 of the
//! text bytes plus the complete [`ParseConfig`] and the parser format version;
//! every path that presents the same bytes after confirmation shares the one
//! immutable text allocation and the one raw [`ParseOutput`] per config.
//! Content entries hold no path, URI, source root, local `FileId` or project
//! binding, so they are safe to reuse across worktrees. Path-sensitive derived
//! data (`ParsedFile`, annotation facts keyed by `DeclIdentity`, SDK models,
//! overlays and diagnostics) never enters this holder.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use crate::base_db::{
    DirCursor, DirListing, DirPage, DirPageSnapshot, DirSnapshot, InputError, LoaderIo, path_key,
};
use crate::syntax::{ParseConfig, ParseOutput};
use crate::text::{BackingLedger, BackingPolicy, FileText, WeakFileText};

const MAX_REMEMBERED_ALIASES: usize = 4096;
/// Bound on the root -> observation-generation registry. A root's entry is
/// cheap, but workspace folders can be added and removed for a whole session;
/// clearing keeps the registry bounded. Generations are monotonic, so a cleared
/// root cannot collide with a cached model keyed by an older generation.
const MAX_SHARED_SDK_ROOTS: usize = 4096;

/// The raw parser output layout and derivation a content entry may reuse.
///
/// The cache is process-local, so a restart clears it; the value is still part
/// of the content key so a future persisted store cannot mix outputs produced
/// by different parser/derived-format versions. Bump it when `ParseOutput` or
/// the derivation that reads it changes in a way that makes an existing entry
/// semantically stale.
const PARSE_FORMAT_VERSION: u16 = 1;

/// Reclaimable cache ownership and externally pinned immutable objects.
/// Payload accounting excludes map/allocator overhead and can overlap host accounting.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct SharedInputStats {
    pub budget_bytes: usize,
    pub cache_owned_bytes: usize,
    pub externally_retained_text_bytes: usize,
    pub externally_retained_parse_bytes: usize,
    pub alias_entries: usize,
    /// Live content identities in the weak registry: one per unique text
    /// content, not per physical path. Project/snapshot pins are reported by
    /// `externally_retained_*`, overlays by the private input lease.
    pub content_entries: usize,
    /// Physical text payload of the live content slots: every unique text is
    /// counted once, no matter how many worktree paths observe it. This is the
    /// deduplicated counterpart of `contexts[].logicalInputBytes`, which
    /// charges each project slot its own length and therefore overlaps.
    pub unique_text_bytes: usize,
    /// Physical raw-parse payload of the live content slots, summed over their
    /// live `ParseOutput`s. A second project observing the same bytes under the
    /// same `ParseConfig` adds nothing here.
    pub unique_parse_bytes: usize,
    pub reads: usize,
    pub parses: usize,
    pub annotation_extractions: usize,
    pub externally_retained_annotation_bytes: usize,
    pub inflight_reads: usize,
    pub inflight_read_source_bytes: usize,
    pub inflight_read_bytes_unavailable: bool,
    pub inflight_parses: usize,
    pub inflight_parse_bytes: Option<usize>,
}

#[derive(Debug, Default)]
struct Slot(Mutex<Option<Generation>>, u64);

#[derive(Debug)]
struct Generation {
    version: [u8; 32],
    /// The content entry this path observed. It is weak on purpose: the
    /// content cache owns the text/parse payload, so evicting that entry must
    /// also make every path mapping that points at it miss and re-read rather
    /// than pin unaccounted bytes.
    content: Weak<ContentSlot>,
}

/// One immutable text and its raw parses, addressable by content identity.
///
/// `text_bytes`/`parse_bytes` mirror the installed payload so `stats()` can
/// report the unique physical sizes without taking the slot lock: a parse holds
/// that lock for its whole build, and observability must not wait on it.
#[derive(Debug, Default)]
struct ContentSlot {
    content: Mutex<Option<Content>>,
    text_bytes: AtomicUsize,
    parse_bytes: AtomicUsize,
}

#[derive(Debug)]
struct Content {
    text: FileText,
    parses: HashMap<ContentParseKey, Arc<ParseOutput>>,
    cached: Arc<AtomicBool>,
}

impl Content {
    fn bytes(&self) -> usize {
        self.text.len()
            + self
                .parses
                .values()
                .map(|output| super::query::output_bytes(output))
                .sum::<usize>()
    }
}

/// The full key of one reusable raw parse: text content is the map address,
/// and this is the per-content sub-key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ContentParseKey {
    format: u16,
    config: ParseConfig,
}

impl ContentParseKey {
    fn of(config: ParseConfig) -> ContentParseKey {
        ContentParseKey {
            format: PARSE_FORMAT_VERSION,
            config,
        }
    }
}

#[derive(Debug)]
struct Resident {
    slot: Arc<ContentSlot>,
    bytes: usize,
    cached: Arc<AtomicBool>,
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.cached.store(false, Ordering::Release);
    }
}

struct Flight<'a>(&'a AtomicUsize);
impl<'a> Flight<'a> {
    fn start(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ReadBytes<'a>(&'a AtomicUsize, usize);
impl Drop for ReadBytes<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

/// Restores the content payload's cache ownership when a builder unwinds.
///
/// A parse flight detaches the entry before construction so an in-flight
/// object is never counted as resident. If the builder panics, the content is
/// still the one valid text object for those bytes and must be reclaimable
/// again; otherwise the next retry would miss and parse a second copy.
struct RestoreContent<'a> {
    inputs: &'a SharedInputs,
    digest: [u8; 32],
    slot: Option<Arc<ContentSlot>>,
    bytes: usize,
    cached: Arc<AtomicBool>,
}

impl Drop for RestoreContent<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.inputs
                .retain(self.digest, slot, self.bytes, Arc::clone(&self.cached));
        }
    }
}

/// One loader shared by the workspace. Reads singleflight per physical path;
/// raw parses singleflight per content key. Unrelated paths never hold a
/// process-wide lock during IO.
#[derive(Debug)]
pub struct SharedInputs {
    inner: Arc<dyn LoaderIo>,
    budget: usize,
    observed_snapshot: bool,
    payload_budget: usize,
    annotations: super::sdk_surface::AnnotationFacts,
    state: Mutex<State>,
    reads: AtomicUsize,
    parses: AtomicUsize,
    inflight_reads: AtomicUsize,
    inflight_read_bytes: AtomicUsize,
    unknown_reads: AtomicUsize,
    inflight_parses: AtomicUsize,
}

#[derive(Debug, Default)]
struct State {
    slots: HashMap<PathBuf, Arc<Slot>>,
    /// Content identity -> the one text/raw-parse object for those bytes.
    content: HashMap<[u8; 32], Weak<ContentSlot>>,
    resident: VecDeque<Resident>,
    bytes: usize,
    operations_until_prune: usize,
    #[cfg(test)]
    prune_runs: usize,
    next_epoch: u64,
    aliases: HashMap<PathBuf, PathBuf>,
    alias_order: VecDeque<PathBuf>,
    texts: Vec<(WeakFileText, Arc<AtomicBool>)>,
    parses: Vec<(Weak<ParseOutput>, usize, Arc<AtomicBool>)>,
    /// Monotonic observation generation per registered physical root. A
    /// watcher/reload invalidation bumps every root the path can affect, so a
    /// derived model keyed with [`SharedInputs::generation_for`] cannot hit an
    /// older observation.
    sdk_generation: u64,
    sdk_generations: HashMap<PathBuf, u64>,
}

impl SharedInputs {
    pub fn new(inner: Arc<dyn LoaderIo>, budget_bytes: usize) -> Self {
        Self {
            inner,
            budget: budget_bytes,
            observed_snapshot: false,
            payload_budget: budget_bytes - budget_bytes / 4,
            annotations: super::sdk_surface::AnnotationFacts::with_budget(
                super::sdk_surface::FactsBudget {
                    max_entries: super::sdk_surface::FactsBudget::default().max_entries,
                    max_bytes: budget_bytes / 4,
                },
            ),
            state: Mutex::new(State::default()),
            reads: AtomicUsize::new(0),
            parses: AtomicUsize::new(0),
            inflight_reads: AtomicUsize::new(0),
            inflight_read_bytes: AtomicUsize::new(0),
            unknown_reads: AtomicUsize::new(0),
            inflight_parses: AtomicUsize::new(0),
        }
    }

    /// Freeze versionless physical inputs until an explicit workspace
    /// observation. The owner must invalidate before watcher/reload fan-out.
    pub fn observed(inner: Arc<dyn LoaderIo>, budget_bytes: usize) -> Self {
        Self {
            observed_snapshot: true,
            ..Self::new(inner, budget_bytes)
        }
    }

    /// Invalidate before fan-out to consumers. Directory events invalidate
    /// descendants, and remembered aliases also work after deletion.
    pub fn invalidate(&self, path: &Path) {
        let lexical = path_key(path);
        let canonical = self.inner.canonical_dir(path);
        let mut state = self.state.lock().expect("shared inputs state");
        let known = state.aliases.get(&lexical).cloned();
        if known.is_none() && canonical.is_none() {
            // A deleted alias may have left the bounded history. Clearing is
            // conservative; guessing it was unrelated could retain old bytes.
            // Content entries are path-free, but with the affected paths
            // unknowable the reclaimable cache is dropped whole; old consumers
            // keep their immutable objects.
            self.annotations.invalidate(&[PathBuf::new()]);
            state.resident.clear();
            state.bytes = 0;
            state.slots.clear();
            state.content.clear();
            state.aliases.clear();
            state.alias_order.clear();
            Self::bump_all_sdk_generations(&mut state);
            Self::prune(&mut state);
            return;
        }
        let alias_descendants: Vec<_> = state
            .aliases
            .iter()
            .filter(|(alias, _)| alias.starts_with(&lexical))
            .map(|(_, key)| key.clone())
            .collect();
        let mut fact_roots = alias_descendants.clone();
        fact_roots.push(lexical.clone());
        fact_roots.extend(canonical.clone());
        fact_roots.extend(known.clone());
        self.annotations.invalidate(&fact_roots);
        let affected = |key: &Path| {
            key.starts_with(&lexical)
                || canonical.as_ref().is_some_and(|root| key.starts_with(root))
                || known.as_ref().is_some_and(|root| key.starts_with(root))
                || alias_descendants.iter().any(|root| key.starts_with(root))
        };
        // Only the path slots are invalidated. A content entry is addressed by
        // its bytes, not by this path: an edit presents a new digest, and an
        // unchanged file may keep sharing the same immutable object.
        state.slots.retain(|key, _| !affected(key));
        state
            .aliases
            .retain(|alias, key| !affected(alias) && !affected(key));
        Self::bump_sdk_generations(&mut state, &lexical, canonical.as_deref(), known.as_deref());
        Self::prune(&mut state);
    }

    /// The observation generation of `root`: the value a process-owned model
    /// derived from this root may use as a cache key. Registering a root and
    /// reading its generation are one step, so an invalidation that arrives
    /// before the first model load still starts the first key at a clean value.
    ///
    /// The generation is conservative: any invalidation under, at, or above a
    /// registered root bumps it. Equal generations therefore mean "no
    /// invalidation touched this root", not a content digest; callers that need
    /// byte identity still recheck the provider version.
    pub fn generation_for(&self, root: &Path) -> u64 {
        let lexical = path_key(root);
        let canonical = self.inner.canonical_dir(root);
        let mut state = self.state.lock().expect("shared inputs state");
        let mut observed = None;
        for key in std::iter::once(&lexical).chain(canonical.iter()) {
            if let Some(generation) = state.sdk_generations.get(key) {
                observed =
                    Some(observed.map_or(*generation, |current: u64| current.max(*generation)));
            }
        }
        if let Some(generation) = observed {
            state.sdk_generations.entry(lexical).or_insert(generation);
            if let Some(canonical) = canonical {
                state.sdk_generations.entry(canonical).or_insert(generation);
            }
            return generation;
        }
        if state.sdk_generations.len() >= MAX_SHARED_SDK_ROOTS {
            state.sdk_generations.clear();
            // A cleared registry cannot prove an old key is unrelated; start
            // the next registration at a fresh global value.
            Self::advance_sdk_generation(&mut state);
        }
        let generation = state.sdk_generation;
        state.sdk_generations.insert(lexical, generation);
        if let Some(canonical) = canonical {
            state.sdk_generations.insert(canonical, generation);
        }
        generation
    }

    fn advance_sdk_generation(state: &mut State) -> u64 {
        state.sdk_generation = state
            .sdk_generation
            .checked_add(1)
            .expect("shared SDK generation exhausted");
        state.sdk_generation
    }

    /// Bump every registered root whose observed files can include `path`.
    /// Roots are canonical registries; the lexical path, its canonical
    /// spelling and a remembered alias all count as the same observation.
    fn bump_sdk_generations(
        state: &mut State,
        lexical: &Path,
        canonical: Option<&Path>,
        known: Option<&Path>,
    ) {
        let affected: Vec<PathBuf> = state
            .sdk_generations
            .keys()
            .filter(|key| {
                key.starts_with(lexical)
                    || lexical.starts_with(key.as_path())
                    || canonical.is_some_and(|root| {
                        key.starts_with(root) || root.starts_with(key.as_path())
                    })
                    || known.is_some_and(|root| {
                        key.starts_with(root) || root.starts_with(key.as_path())
                    })
            })
            .cloned()
            .collect();
        // Advance even when no root is registered: a registry that was cleared
        // at its bound must not hand the next root the value an old cache key
        // was built with.
        let generation = Self::advance_sdk_generation(state);
        for key in affected {
            state.sdk_generations.insert(key, generation);
        }
    }

    fn bump_all_sdk_generations(state: &mut State) {
        let next = Self::advance_sdk_generation(state);
        for generation in state.sdk_generations.values_mut() {
            *generation = next;
        }
    }

    /// Drop cache ownership; existing snapshots retain their immutable bytes.
    pub fn clear(&self) {
        self.annotations.invalidate(&[PathBuf::new()]);
        let mut state = self.state.lock().expect("shared inputs state");
        state.resident.clear();
        state.bytes = 0;
        state.slots.clear();
        state.content.clear();
        state.aliases.clear();
        state.alias_order.clear();
        Self::bump_all_sdk_generations(&mut state);
        Self::prune(&mut state);
    }

    // Dead weak records are harmless during lookup. Sweep after a number of
    // operations proportional to the metadata being swept, so bulk SDK reads
    // do not traverse the entire cache on every file.
    fn maybe_prune(state: &mut State) {
        if state.operations_until_prune == 0 {
            Self::prune(state);
        }
        state.operations_until_prune -= 1;
    }

    fn prune(state: &mut State) {
        #[cfg(test)]
        {
            state.prune_runs += 1;
        }
        // A path slot is metadata plus a weak content link; it is only useful
        // while the content cache still owns that entry. `try_lock` keeps the
        // state lock from waiting on a slot a reader owns, so the order is
        // still state -> (non-blocking) slot.
        state.slots.retain(|_, slot| {
            // The map owns one reference. A second reference means a reader, or
            // a creator that inserted the slot and has not published its
            // generation under the slot lock yet. Dropping the slot here would
            // split that creator's single flight into a second read (and make
            // its later "is this still the current slot" check fail), so a
            // referenced slot always survives this pass.
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            match slot.0.try_lock() {
                Ok(held) => held
                    .as_ref()
                    .is_some_and(|generation| generation.content.upgrade().is_some()),
                Err(_) => true,
            }
        });
        state.content.retain(|_, value| value.strong_count() > 0);
        state.aliases.retain(|_, key| state.slots.contains_key(key));
        state
            .alias_order
            .retain(|alias| state.aliases.contains_key(alias));
        state.texts.retain(|(text, _)| text.upgrade().is_some());
        state
            .parses
            .retain(|(parse, _, _)| parse.strong_count() > 0);
        state.operations_until_prune = (state.slots.len()
            + state.content.len()
            + state.aliases.len()
            + state.texts.len()
            + state.parses.len())
        .max(32);
    }

    fn detach(&self, slot: &Arc<ContentSlot>) {
        let mut state = self.state.lock().expect("shared inputs state");
        state
            .resident
            .retain(|resident| !Arc::ptr_eq(&resident.slot, slot));
        state.bytes = state.resident.iter().map(|resident| resident.bytes).sum();
    }

    fn retain(
        &self,
        digest: [u8; 32],
        slot: Arc<ContentSlot>,
        bytes: usize,
        cached: Arc<AtomicBool>,
    ) {
        let mut state = self.state.lock().expect("shared inputs state");
        self.retain_locked(&mut state, digest, slot, bytes, cached);
    }

    fn retain_locked(
        &self,
        state: &mut State,
        digest: [u8; 32],
        slot: Arc<ContentSlot>,
        bytes: usize,
        cached: Arc<AtomicBool>,
    ) {
        // A collision keeps its read private: the index still points at the
        // first content under this digest, so this slot is never admitted.
        if !state
            .content
            .get(&digest)
            .and_then(Weak::upgrade)
            .is_some_and(|current| Arc::ptr_eq(&current, &slot))
        {
            return;
        }
        state
            .resident
            .retain(|resident| !Arc::ptr_eq(&resident.slot, &slot));
        state.bytes = state.resident.iter().map(|resident| resident.bytes).sum();
        if bytes > 0 && bytes <= self.payload_budget {
            while state.bytes > self.payload_budget - bytes {
                let Some(victim) = state.resident.pop_front() else {
                    break;
                };
                state.bytes -= victim.bytes;
            }
            state.bytes += bytes;
            state.resident.push_back(Resident {
                slot,
                bytes,
                cached: Arc::clone(&cached),
            });
            cached.store(true, Ordering::Release);
        }
        Self::maybe_prune(state);
    }

    pub fn stats(&self) -> SharedInputStats {
        // The unique payload is read from the live content slots, not from the
        // path slots: two worktrees that present the same bytes share one slot
        // and are charged once. The slot locks are taken after the state lock is
        // released because the parse path takes them in the opposite order
        // (slot, then state for `detach`), and a stats walk must not invert it.
        let (
            cache_owned_bytes,
            externally_retained_text_bytes,
            externally_retained_parse_bytes,
            alias_entries,
            content_entries,
            live_slots,
        ) = {
            let mut state = self.state.lock().expect("shared inputs state");
            Self::prune(&mut state);
            let cache_owned_bytes = state.bytes + self.annotations.bytes();
            let externally_retained_text_bytes = state
                .texts
                .iter()
                .filter_map(|(text, cached)| text.upgrade().map(|text| (text, cached)))
                .filter(|(text, cached)| {
                    text.owner_count() > if cached.load(Ordering::Acquire) { 2 } else { 1 }
                })
                .map(|(text, _)| text.len())
                .sum();
            let externally_retained_parse_bytes = state
                .parses
                .iter()
                .filter_map(|(parse, bytes, cached)| {
                    parse.upgrade().map(|parse| (parse, *bytes, cached))
                })
                .filter(|(parse, _, cached)| {
                    Arc::strong_count(parse) > if cached.load(Ordering::Acquire) { 2 } else { 1 }
                })
                .map(|(_, bytes, _)| bytes)
                .sum();
            let alias_entries = state.aliases.len();
            let content_entries = state.content.len();
            let live_slots: Vec<Arc<ContentSlot>> =
                state.content.values().filter_map(Weak::upgrade).collect();
            (
                cache_owned_bytes,
                externally_retained_text_bytes,
                externally_retained_parse_bytes,
                alias_entries,
                content_entries,
                live_slots,
            )
        };
        let unique_text_bytes = live_slots
            .iter()
            .map(|slot| slot.text_bytes.load(Ordering::Acquire))
            .sum();
        let unique_parse_bytes = live_slots
            .iter()
            .map(|slot| slot.parse_bytes.load(Ordering::Acquire))
            .sum();
        let inflight_parses = self.inflight_parses.load(Ordering::Relaxed);
        SharedInputStats {
            budget_bytes: self.budget,
            cache_owned_bytes,
            externally_retained_text_bytes,
            externally_retained_parse_bytes,
            alias_entries,
            content_entries,
            unique_text_bytes,
            unique_parse_bytes,
            reads: self.reads.load(Ordering::Relaxed),
            parses: self.parses.load(Ordering::Relaxed),
            annotation_extractions: self.annotations.extractions(),
            externally_retained_annotation_bytes: self.annotations.pinned_bytes(),
            inflight_reads: self.inflight_reads.load(Ordering::Relaxed),
            inflight_read_source_bytes: self.inflight_read_bytes.load(Ordering::Relaxed),
            inflight_read_bytes_unavailable: self.unknown_reads.load(Ordering::Relaxed) > 0,
            inflight_parses,
            inflight_parse_bytes: if inflight_parses == 0 { Some(0) } else { None },
        }
    }

    fn read_uncached(&self, file: &Path) -> Result<FileText, InputError> {
        let _flight = Flight::start(&self.inflight_reads);
        let size = self
            .inner
            .file_size(file)
            .and_then(|size| usize::try_from(size).ok());
        let _unknown = size.is_none().then(|| Flight::start(&self.unknown_reads));
        let bytes = size.unwrap_or(0);
        self.inflight_read_bytes.fetch_add(bytes, Ordering::Relaxed);
        let _bytes = ReadBytes(&self.inflight_read_bytes, bytes);
        self.reads.fetch_add(1, Ordering::Relaxed);
        let text = self.inner.read_file_text(file)?;
        let _ = text.content_digest();
        Ok(text)
    }

    pub(crate) fn annotation_facts(&self) -> super::sdk_surface::AnnotationFacts {
        self.annotations.clone()
    }

    pub(crate) fn annotation_identity(
        &self,
        mut identity: super::sdk_surface::DeclIdentity,
    ) -> super::sdk_surface::DeclIdentity {
        if let Some(canonical) = self
            .state
            .lock()
            .expect("shared inputs state")
            .aliases
            .get(&identity.module)
        {
            identity.module = canonical.clone();
        }
        identity
    }

    /// A parse that cannot be shared (no content entry, an unversioned read or
    /// a digest collision). It is still a raw parse execution at this layer.
    fn standalone(&self, build: impl FnOnce() -> ParseOutput) -> Arc<ParseOutput> {
        let output = Arc::new(build());
        self.parses.fetch_add(1, Ordering::Relaxed);
        output
    }

    /// Only raw disk syntax crosses projects; the caller wraps this output in
    /// its own ParsedFile with its own source-root/revision identity.
    ///
    /// The lookup is by content, never by path: one immutable parse serves
    /// every worktree that presents the same text and `ParseConfig`, and a
    /// missing or colliding content entry falls back to `build` instead of
    /// sharing something unproven. A build that races another ask of the same
    /// content key blocks on the content lock, so the key has one allocation.
    pub(crate) fn parse(
        &self,
        config: ParseConfig,
        text: &FileText,
        build: impl FnOnce() -> ParseOutput,
    ) -> Arc<ParseOutput> {
        let digest = text.content_digest();
        let slot = {
            let mut state = self.state.lock().expect("shared inputs state");
            Self::maybe_prune(&mut state);
            state.content.get(&digest).and_then(Weak::upgrade)
        };
        let Some(slot) = slot else {
            return self.standalone(build);
        };
        let mut held = slot.content.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(content) = held.as_mut() else {
            return self.standalone(build);
        };
        // A digest collision, or text the owner never interned (a
        // non-cacheable read), is not evidence of equal bytes: never share.
        if !content.text.shares_text_with(text) {
            return self.standalone(build);
        }
        let key = ContentParseKey::of(config);
        if let Some(output) = content.parses.get(&key) {
            return Arc::clone(output);
        }
        self.detach(&slot);
        let mut restore = RestoreContent {
            inputs: self,
            digest,
            slot: Some(Arc::clone(&slot)),
            bytes: content.text.len(),
            cached: Arc::clone(&content.cached),
        };
        let _flight = Flight::start(&self.inflight_parses);
        let output = Arc::new(build());
        self.parses.fetch_add(1, Ordering::Relaxed);
        content.parses.insert(key, Arc::clone(&output));
        let output_bytes = super::query::output_bytes(&output);
        slot.parse_bytes.fetch_add(output_bytes, Ordering::Release);
        let bytes = output_bytes + content.text.len();
        let resident_bytes = content.bytes();
        let cached = Arc::clone(&content.cached);
        self.state
            .lock()
            .expect("shared inputs state")
            .parses
            .push((Arc::downgrade(&output), bytes, Arc::clone(&cached)));
        self.retain(digest, Arc::clone(&slot), resident_bytes, cached);
        restore.slot = None;
        drop(held);
        output
    }

    /// Intern `text` under its content identity and return the one shared
    /// generation for those bytes.
    ///
    /// The first reader installs the entry; later readers verify the bytes
    /// before reusing it, so a SHA-256 collision can never hand back another
    /// file's text or parse. A collision keeps this read private and does not
    /// overwrite the installed entry (fail closed).
    fn intern_text(&self, text: FileText) -> (FileText, Option<Arc<ContentSlot>>) {
        let digest = text.content_digest();
        let slot = {
            let mut state = self.state.lock().expect("shared inputs state");
            Self::maybe_prune(&mut state);
            match state.content.get(&digest).and_then(Weak::upgrade) {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(ContentSlot::default());
                    state.content.insert(digest, Arc::downgrade(&slot));
                    slot
                }
            }
        };
        let mut held = slot.content.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(content) = held.as_ref() {
            if content.text.text() != text.text() {
                return (text, None);
            }
            let shared = content.text.clone();
            let bytes = content.bytes();
            let cached = Arc::clone(&content.cached);
            drop(held);
            self.retain(digest, Arc::clone(&slot), bytes, cached);
            return (shared, Some(slot));
        }
        let cached = Arc::new(AtomicBool::new(false));
        *held = Some(Content {
            text: text.clone(),
            parses: HashMap::new(),
            cached: Arc::clone(&cached),
        });
        slot.text_bytes.store(text.len(), Ordering::Release);
        self.state
            .lock()
            .expect("shared inputs state")
            .texts
            .push((text.downgrade(), Arc::clone(&cached)));
        let bytes = text.len();
        drop(held);
        self.retain(digest, Arc::clone(&slot), bytes, cached);
        (text, Some(slot))
    }
}

impl LoaderIo for SharedInputs {
    fn file_version(&self, file: &Path) -> Option<[u8; 32]> {
        self.inner.file_version(file)
    }
    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }
    fn input_is_reading(&self, file: &Path) -> bool {
        let lexical = path_key(file);
        let key = self.inner.canonical_dir(file).unwrap_or(lexical);
        let slot = {
            let state = self.state.lock().expect("shared inputs state");
            state.slots.get(&key).cloned()
        };
        slot.is_some_and(|slot| slot.0.try_lock().is_err())
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.read_file_text(file).map(|text| text.shared())
    }
    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        self.inner.read_bytes(file, limit)
    }
    fn read_file_text(&self, file: &Path) -> Result<FileText, InputError> {
        let lexical = path_key(file);
        let key = self
            .inner
            .canonical_dir(file)
            .unwrap_or_else(|| lexical.clone());
        let provider_version = self.inner.file_version(&key);
        if provider_version.is_none() && !self.observed_snapshot {
            return self.read_uncached(file);
        }
        let slot = {
            let mut state = self.state.lock().expect("shared inputs state");
            Self::maybe_prune(&mut state);
            let slot = match state.slots.get(&key) {
                Some(slot) => Arc::clone(slot),
                None => {
                    state.next_epoch = state
                        .next_epoch
                        .checked_add(1)
                        .expect("shared input epoch exhausted");
                    let slot = Arc::new(Slot(Mutex::new(None), state.next_epoch));
                    state.slots.insert(key.clone(), Arc::clone(&slot));
                    slot
                }
            };
            if !state.aliases.contains_key(&lexical) {
                while state.aliases.len() >= MAX_REMEMBERED_ALIASES {
                    if let Some(old) = state.alias_order.pop_front() {
                        state.aliases.remove(&old);
                    } else {
                        break;
                    }
                }
                state.alias_order.push_back(lexical.clone());
            }
            state.aliases.insert(lexical, key.clone());
            slot
        };
        let version = provider_version.unwrap_or_else(|| {
            let mut version = [0; 32];
            version[..8].copy_from_slice(&slot.1.to_le_bytes());
            version[8..16].copy_from_slice(b"observed");
            version
        });
        let mut held = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(generation) = held.as_ref()
            && generation.version == version
            && let Some(content) = generation.content.upgrade()
        {
            // Lock order is slot -> content -> state everywhere: a build holds
            // the content lock and needs state only for accounting, so taking
            // state first and then content could deadlock.
            let retained = {
                let content_held = content
                    .content
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                content_held.as_ref().map(|shared| {
                    (
                        shared.text.clone(),
                        shared.bytes(),
                        Arc::clone(&shared.cached),
                    )
                })
            };
            if let Some((text, bytes, cached)) = retained {
                let mut state = self.state.lock().expect("shared inputs state");
                if !state
                    .slots
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &slot))
                {
                    return Err(InputError::unreadable(
                        file,
                        "input invalidated during shared load",
                    ));
                }
                self.retain_locked(&mut state, text.content_digest(), content, bytes, cached);
                drop(state);
                drop(held);
                return Ok(text);
            }
        }
        let text = self.read_uncached(&key)?;
        let version_still_current =
            provider_version.is_none() || self.inner.file_version(&key) == provider_version;
        let state = self.state.lock().expect("shared inputs state");
        let current = state
            .slots
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &slot));
        if !current || !version_still_current {
            return Err(InputError::unreadable(
                file,
                "input changed during shared load",
            ));
        }
        drop(state);
        let (text, content) = self.intern_text(text);
        // Publish the path generation only if this observation is still the
        // current one. The content entry is path-free and survives as a
        // byte-addressed object, so a later observation with the same bytes may
        // still reuse it; this path never serves the invalidated read. A digest
        // collision leaves the slot empty instead of pinning unaccounted text.
        let Some(content) = content else {
            *held = None;
            return Ok(text);
        };
        let state = self.state.lock().expect("shared inputs state");
        if !state
            .slots
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            return Err(InputError::unreadable(
                file,
                "input invalidated during shared load",
            ));
        }
        *held = Some(Generation {
            version,
            content: Arc::downgrade(&content),
        });
        drop(state);
        drop(held);
        Ok(text)
    }
    fn canonical_dir(&self, path: &Path) -> Option<PathBuf> {
        self.inner.canonical_dir(path)
    }
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        self.inner.read_link(path)
    }
    fn backing_policy(&self) -> Option<&BackingPolicy> {
        self.inner.backing_policy()
    }
    fn backing_ledger(&self) -> Option<Arc<BackingLedger>> {
        self.inner.backing_ledger()
    }
    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page(dir, limit, after)
    }
    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        self.inner.read_dir_page_snapshot(dir, limit, budget)
    }
    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page_from(snapshot, limit, after)
    }
    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        self.inner.read_dir(dir, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::base_db::{FsLoaderIo, InputTransaction, MemLoaderIo};
    use crate::project::SdkVersions;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use crate::syntax::parse_file_with_config;
    use crate::text::LanguageKind;

    const FILE: &str = "/shared/sdk/shared.d.ets";
    const SOURCE: &str = "export const value: number = 1;\n";

    fn fixture(budget: usize) -> (Arc<MemLoaderIo>, Arc<SharedInputs>) {
        let io = Arc::new(MemLoaderIo::default());
        io.add_file(FILE, SOURCE);
        let shared = Arc::new(SharedInputs::new(io.clone(), budget));
        (io, shared)
    }

    fn host(shared: &Arc<SharedInputs>, digest: &str) -> AnalysisHost {
        host_at(shared, digest, Path::new(FILE))
    }

    fn host_at(shared: &Arc<SharedInputs>, digest: &str, path: &Path) -> AnalysisHost {
        let model = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/shared"),
            workspace_uri: "file:///shared".to_owned(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: digest.to_owned(),
        });
        let mut host =
            AnalysisHost::with_loader_io(model, Arc::new(SdkModel::empty()), shared.clone())
                .with_shared_inputs(shared.clone());
        let mut transaction = InputTransaction::new();
        transaction.set_file_text(
            path.to_path_buf(),
            shared.read_file_text(path).unwrap(),
            None,
            Some(LanguageKind::ArkTs),
        );
        host.apply(transaction);
        host
    }

    #[test]
    fn production_hosts_share_reads_and_raw_parse_but_not_local_wrappers_or_overlays() {
        let (io, shared) = fixture(1_000_000);
        let mut first = host(&shared, "product-A");
        let second = host(&shared, "product-B");
        let a = first.snapshot().parse_file(Path::new(FILE)).unwrap();
        let b = second.snapshot().parse_file(Path::new(FILE)).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a.output, &b.output));
        assert!(a.text.shares_text_with(&b.text));
        assert_eq!(io.text_reads().len(), 1);
        assert_eq!((shared.stats().reads, shared.stats().parses), (1, 1));
        first.open(crate::text::Document::from_path(
            "file:///shared/sdk/shared.d.ets",
            Path::new(FILE),
            1,
            "export const overlay = true;",
        ));
        let overlay = first.snapshot().parse_file(Path::new(FILE)).unwrap();
        assert!(!Arc::ptr_eq(&overlay.output, &b.output));
        assert_eq!(
            second
                .snapshot()
                .parse_file(Path::new(FILE))
                .unwrap()
                .text
                .text(),
            SOURCE
        );
        assert_eq!(shared.stats().parses, 1);
        drop(overlay);

        let baseline = Arc::new(SharedInputs::new(io.clone(), 0));
        let independent = host(&baseline, "baseline")
            .snapshot()
            .parse_file(Path::new(FILE))
            .unwrap();
        assert_eq!(
            format!("{:?}", a.output.module),
            format!("{:?}", independent.output.module)
        );
        drop((first, second, a, b, independent));
        shared.clear();
        let stats = shared.stats();
        assert_eq!(
            (
                stats.cache_owned_bytes,
                stats.externally_retained_text_bytes,
                stats.externally_retained_parse_bytes
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn sdk_observation_generations_are_scoped_to_the_invalidated_root() {
        let (_, shared) = fixture(1_000_000);
        let first = shared.generation_for(Path::new("/shared/sdk"));
        let other = shared.generation_for(Path::new("/other/sdk"));
        shared.read_file_text(Path::new(FILE)).unwrap();
        shared.invalidate(Path::new(FILE));
        assert_ne!(shared.generation_for(Path::new("/shared/sdk")), first);
        assert_eq!(shared.generation_for(Path::new("/other/sdk")), other);

        shared.clear();
        let after_clear = shared.generation_for(Path::new("/shared/sdk"));
        assert_ne!(after_clear, first);
        assert_eq!(
            shared.generation_for(Path::new("/other/sdk")),
            after_clear,
            "a clear publishes one new generation for every registered root"
        );
    }

    #[test]
    fn module_library_files_share_by_actual_path_and_same_names_do_not_mix() {
        let (io, shared) = fixture(1_000_000);
        let common = "/workspace/shared/oh_modules/@ohos/library/index.ets";
        let a_path = "/workspace/a/oh_modules/pkg/index.ets";
        let b_path = "/workspace/b/oh_modules/pkg/index.ets";
        io.add_file(common, "export const common = 1;\n")
            .add_file(a_path, "export const a = 1;\n")
            .add_file(b_path, "export const b = 2;\n");

        let first = host_at(&shared, "project-a", Path::new(common));
        let second = host_at(&shared, "project-b", Path::new(common));
        let a_common = first.snapshot().parse_file(Path::new(common)).unwrap();
        let b_common = second.snapshot().parse_file(Path::new(common)).unwrap();
        assert!(Arc::ptr_eq(&a_common.output, &b_common.output));
        assert!(a_common.text.shares_text_with(&b_common.text));

        let a = host_at(&shared, "project-a", Path::new(a_path));
        let b = host_at(&shared, "project-b", Path::new(b_path));
        let a_same_name = a.snapshot().parse_file(Path::new(a_path)).unwrap();
        let b_same_name = b.snapshot().parse_file(Path::new(b_path)).unwrap();
        assert!(!Arc::ptr_eq(&a_same_name.output, &b_same_name.output));
        assert!(!a_same_name.text.shares_text_with(&b_same_name.text));
        assert_eq!(a_same_name.text.text(), "export const a = 1;\n");
        assert_eq!(b_same_name.text.text(), "export const b = 2;\n");
        assert_eq!(
            io.text_reads()
                .iter()
                .filter(|path| path.as_path() == Path::new(common))
                .count(),
            1
        );
    }

    #[test]
    fn same_key_concurrent_read_and_compatible_parse_singleflight() {
        let (io, shared) = fixture(1_000_000);
        let outputs = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let text = shared.read_file_text(Path::new(FILE)).unwrap();
                        let config = ParseConfig::default();
                        shared.parse(config, &text, || parse_file_with_config(&text, config))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(
            outputs
                .iter()
                .all(|output| Arc::ptr_eq(output, &outputs[0]))
        );
        assert_eq!((io.text_reads().len(), shared.stats().parses), (1, 1));
    }

    #[test]
    fn content_identity_shares_across_paths_but_parse_modes_do_not_mix() {
        let (io, shared) = fixture(1_000_000);
        let other_path = "/other/worktree/shared.d.ets";
        io.add_file(other_path, SOURCE);
        let text = shared.read_file_text(Path::new(FILE)).unwrap();
        let other = shared.read_file_text(Path::new(other_path)).unwrap();
        assert!(
            text.shares_text_with(&other),
            "the same bytes keep one text generation across paths"
        );
        let a = ParseConfig::default();
        let b = ParseConfig::typescript();
        let first = shared.parse(a, &text, || parse_file_with_config(&text, a));
        let same_content_other_path = shared.parse(a, &other, || parse_file_with_config(&other, a));
        let second = shared.parse(b, &text, || parse_file_with_config(&text, b));
        assert!(
            Arc::ptr_eq(&first, &same_content_other_path),
            "one raw parse per content key"
        );
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a different ParseConfig is a different key"
        );
        assert_eq!(shared.stats().parses, 2);
        assert_eq!(shared.stats().content_entries, 1);
        assert_eq!(io.text_reads().len(), 2, "each path is read once");
    }

    #[test]
    fn two_worktrees_with_the_same_bytes_share_one_text_and_raw_parse() {
        const A: &str = "/workspace/wt-a/entry/src/main/ets/common/Util.ets";
        const B: &str = "/workspace/wt-b/entry/src/main/ets/common/Util.ets";
        const ONLY_B: &str = "/workspace/wt-b/entry/src/main/ets/common/Other.ets";
        let (io, shared) = fixture(1_000_000);
        io.add_file(A, SOURCE)
            .add_file(B, SOURCE)
            .add_file(ONLY_B, "export const other = 2;\n");
        let a = shared.read_file_text(Path::new(A)).unwrap();
        let b = shared.read_file_text(Path::new(B)).unwrap();
        assert!(
            a.shares_text_with(&b),
            "one immutable text generation serves both worktree paths"
        );
        let config = ParseConfig::arkts();
        let parse_a = shared.parse(config, &a, || parse_file_with_config(&a, config));
        let parse_b = shared.parse(config, &b, || parse_file_with_config(&b, config));
        assert!(
            Arc::ptr_eq(&parse_a, &parse_b),
            "one raw parse per content key, not per path"
        );
        // Partial overlap: a file that exists only in one worktree keeps its
        // own content identity and parse.
        let only_b = shared.read_file_text(Path::new(ONLY_B)).unwrap();
        assert!(!a.shares_text_with(&only_b));
        let parse_only_b =
            shared.parse(config, &only_b, || parse_file_with_config(&only_b, config));
        assert!(!Arc::ptr_eq(&parse_a, &parse_only_b));
        assert_eq!(shared.stats().reads, 3, "each path is read once");
        assert_eq!(shared.stats().parses, 2);
        assert_eq!(shared.stats().content_entries, 2);
        assert_eq!(
            io.text_reads()
                .iter()
                .filter(|path| path.as_path() == Path::new(A) || path.as_path() == Path::new(B))
                .count(),
            2,
            "the two worktree paths each incur exactly one provider read"
        );
        // Physical payload is counted per live content identity, so the second
        // worktree path adds neither text nor parse bytes.
        let stats = shared.stats();
        assert_eq!(
            stats.unique_text_bytes,
            SOURCE.len() + "export const other = 2;\n".len(),
            "one text payload per unique content"
        );
        assert_eq!(
            stats.unique_parse_bytes,
            crate::analysis::query::output_bytes(&parse_a)
                + crate::analysis::query::output_bytes(&parse_only_b),
            "one parse payload per unique content"
        );
        assert_eq!(stats.content_entries, 2);
    }

    #[test]
    fn an_edit_publishes_a_new_content_key_while_the_old_snapshot_objects_stay_stable() {
        const A: &str = "/workspace/wt-a/entry/src/main/ets/common/Util.ets";
        const B: &str = "/workspace/wt-b/entry/src/main/ets/common/Util.ets";
        let (io, shared) = fixture(1_000_000);
        io.add_file(A, SOURCE).add_file(B, SOURCE);
        let a_before = shared.read_file_text(Path::new(A)).unwrap();
        let b_before = shared.read_file_text(Path::new(B)).unwrap();
        let config = ParseConfig::arkts();
        let old_parse = shared.parse(config, &a_before, || {
            parse_file_with_config(&a_before, config)
        });
        assert!(Arc::ptr_eq(
            &old_parse,
            &shared.parse(config, &b_before, || panic!("shared content must hit"))
        ));

        io.set_text(A, "export const edited = 7;\n");
        shared.invalidate(Path::new(A));
        let a_after = shared.read_file_text(Path::new(A)).unwrap();
        assert!(
            !a_after.shares_text_with(&a_before),
            "a new key for new bytes"
        );
        let edited = shared.parse(config, &a_after, || {
            parse_file_with_config(&a_after, config)
        });
        assert!(!Arc::ptr_eq(&old_parse, &edited));

        // The other worktree still presents the old bytes and keeps the old
        // immutable generation and parse.
        let b_after = shared.read_file_text(Path::new(B)).unwrap();
        assert_eq!(b_after.text(), SOURCE);
        let old_via_b = shared.parse(config, &b_after, || panic!("old content must hit"));
        assert!(Arc::ptr_eq(&old_parse, &old_via_b));
        assert_eq!(b_before.text(), SOURCE);
        assert_eq!(shared.stats().parses, 2);
    }

    #[test]
    fn concurrent_reads_of_the_same_content_across_paths_merge_into_one_parse() {
        const A: &str = "/workspace/wt-a/entry/src/main/ets/common/Util.ets";
        const B: &str = "/workspace/wt-b/entry/src/main/ets/common/Util.ets";
        let (io, shared) = fixture(1_000_000);
        io.add_file(A, SOURCE).add_file(B, SOURCE);
        let config = ParseConfig::arkts();
        let start = std::sync::Barrier::new(2);
        let outputs = std::thread::scope(|scope| {
            let left = scope.spawn(|| {
                let text = shared.read_file_text(Path::new(A)).unwrap();
                start.wait();
                shared.parse(config, &text, || parse_file_with_config(&text, config))
            });
            let right = scope.spawn(|| {
                let text = shared.read_file_text(Path::new(B)).unwrap();
                start.wait();
                shared.parse(config, &text, || parse_file_with_config(&text, config))
            });
            (left.join().unwrap(), right.join().unwrap())
        });
        assert!(Arc::ptr_eq(&outputs.0, &outputs.1));
        assert_eq!(shared.stats().parses, 1, "one build for one content key");
        assert_eq!(io.text_reads().len(), 2, "each path is still read once");
    }

    #[test]
    fn a_content_digest_collision_fails_closed_without_overwriting_the_entry() {
        let (io, shared) = fixture(1_000_000);
        let first = FileText::new("export const first = 1;\n");
        let second = FileText::new("export const second = 2;\n");
        let second_path = "/collision/second.ets";
        io.add_file(second_path, second.text());
        // Simulate a SHA-256 collision: the entry under `second`'s digest
        // actually holds different bytes.
        let installed = Arc::new(ContentSlot::default());
        let cached = Arc::new(AtomicBool::new(false));
        *installed.content.lock().unwrap() = Some(Content {
            text: first.clone(),
            parses: HashMap::new(),
            cached,
        });
        shared
            .state
            .lock()
            .unwrap()
            .content
            .insert(second.content_digest(), Arc::downgrade(&installed));

        let read = shared.read_file_text(Path::new(second_path)).unwrap();
        assert_eq!(read.text(), second.text());
        assert!(
            !read.shares_text_with(&first),
            "a digest hit with different bytes never shares the text"
        );
        // The installed entry is not overwritten by the colliding read.
        let still = shared
            .state
            .lock()
            .unwrap()
            .content
            .get(&second.content_digest())
            .and_then(Weak::upgrade)
            .unwrap();
        assert_eq!(
            still.content.lock().unwrap().as_ref().unwrap().text.text(),
            first.text()
        );
        let config = ParseConfig::arkts();
        let colliding = shared.parse(config, &read, || parse_file_with_config(&read, config));
        let colliding_again = shared.parse(config, &read, || parse_file_with_config(&read, config));
        assert!(
            !Arc::ptr_eq(&colliding, &colliding_again),
            "the colliding text's parse is never shared, even with itself"
        );
        let installed_parse =
            shared.parse(config, &first, || parse_file_with_config(&first, config));
        assert!(
            !Arc::ptr_eq(&colliding, &installed_parse),
            "a collision falls back to a private parse"
        );
        assert!(
            still
                .content
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .parses
                .is_empty(),
            "the installed content slot never receives the colliding parse"
        );
    }

    #[test]
    fn a_refused_content_budget_claims_no_cache_ownership_or_sharing() {
        const A: &str = "/workspace/wt-a/entry/src/main/ets/common/Util.ets";
        const B: &str = "/workspace/wt-b/entry/src/main/ets/common/Util.ets";
        let (io, shared) = fixture(8);
        io.add_file(A, SOURCE).add_file(B, SOURCE);
        let a = shared.read_file_text(Path::new(A)).unwrap();
        let b = shared.read_file_text(Path::new(B)).unwrap();
        assert!(!a.shares_text_with(&b));
        let config = ParseConfig::arkts();
        let parse_a = shared.parse(config, &a, || parse_file_with_config(&a, config));
        let parse_b = shared.parse(config, &b, || parse_file_with_config(&b, config));
        assert!(!Arc::ptr_eq(&parse_a, &parse_b));
        let stats = shared.stats();
        assert_eq!(stats.cache_owned_bytes, 0);
        assert_eq!(stats.parses, 2);
        assert_eq!(stats.reads, 2);
        assert!(
            stats.externally_retained_text_bytes >= SOURCE.len() * 2,
            "the consumers, not the cache, pin the text: {stats:?}"
        );
    }

    #[test]
    fn disk_version_changes_and_directory_invalidation_preserve_old_snapshots() {
        let (io, shared) = fixture(1_000_000);
        let old = shared.read_file_text(Path::new(FILE)).unwrap();
        io.set_text(FILE, "export const changed = 2;");
        let new = shared.read_file_text(Path::new(FILE)).unwrap();
        assert_eq!(old.text(), SOURCE);
        assert_eq!(new.text(), "export const changed = 2;");
        assert!(!old.shares_text_with(&new));
        shared.invalidate(Path::new("/shared/sdk"));
        io.set_text(FILE, "export const third = 3;");
        let again = shared.read_file_text(Path::new(FILE)).unwrap();
        assert!(!again.shares_text_with(&new));
        assert_eq!(shared.stats().reads, 3);
    }

    #[test]
    fn failed_reads_recover_and_budget_zero_retains_no_payload() {
        let (io, shared) = fixture(0);
        assert!(shared.read_file_text(Path::new("/missing")).is_err());
        io.add_file("/missing", "recovered");
        assert_eq!(
            shared.read_file_text(Path::new("/missing")).unwrap().text(),
            "recovered"
        );
        let text = shared.read_file_text(Path::new(FILE)).unwrap();
        assert_eq!(shared.stats().cache_owned_bytes, 0);
        assert!(shared.stats().externally_retained_text_bytes >= SOURCE.len());
        drop(text);
        assert_eq!(shared.stats().externally_retained_text_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn physical_aliases_share_owned_text_and_deleted_alias_invalidation_works() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual.ets");
        let alias = dir.path().join("alias.ets");
        std::fs::write(&actual, SOURCE).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let shared = SharedInputs::observed(Arc::new(FsLoaderIo), 1_000_000);
        let first = shared.read_file_text(&actual).unwrap();
        let second = shared.read_file_text(&alias).unwrap();
        assert!(first.shares_text_with(&second));
        std::fs::remove_file(&alias).unwrap();
        std::fs::write(&actual, "export const changed = 2;\n").unwrap();
        shared.invalidate(&alias);
        let third = shared.read_file_text(&actual).unwrap();
        assert!(!third.shares_text_with(&first));
        assert_eq!(third.text(), "export const changed = 2;\n");
        assert_eq!(shared.stats().reads, 2);
    }
    #[test]
    fn held_parse_flight_keeps_budget_and_pins_observable_without_slot_lock() {
        let (io, shared) = fixture(128);
        io.add_file("/shared/other.ets", "export const other = 2;");
        let text = shared.read_file_text(Path::new(FILE)).unwrap();
        let entered = std::sync::Barrier::new(2);
        let release = std::sync::Barrier::new(2);
        let parsed = std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                shared.parse(ParseConfig::default(), &text, || {
                    entered.wait();
                    release.wait();
                    parse_file_with_config(&text, ParseConfig::default())
                })
            });
            entered.wait();
            let during = shared.stats();
            assert_eq!(during.inflight_parses, 1);
            assert_eq!(during.inflight_parse_bytes, None);
            assert_eq!(
                during.cache_owned_bytes, 0,
                "mutating flight detached before construction"
            );
            assert!(during.externally_retained_text_bytes >= SOURCE.len());
            let other = shared
                .read_file_text(Path::new("/shared/other.ets"))
                .unwrap();
            assert!(shared.stats().cache_owned_bytes <= 128);
            release.wait();
            (task.join().unwrap(), other)
        });
        let completed = shared.stats();
        assert!(completed.cache_owned_bytes <= 128);
        assert_eq!(completed.inflight_parses, 0);
        assert!(completed.externally_retained_parse_bytes > 0);
        shared.clear();
        assert_eq!(shared.stats().cache_owned_bytes, 0);
        drop((parsed, text));
        assert_eq!(shared.stats().externally_retained_parse_bytes, 0);
    }

    #[derive(Debug)]
    struct BlockedIo {
        inner: Arc<MemLoaderIo>,
        entered: std::sync::Barrier,
        release: std::sync::Barrier,
        first: AtomicBool,
        versioned: bool,
    }
    impl LoaderIo for BlockedIo {
        fn file_version(&self, path: &Path) -> Option<[u8; 32]> {
            self.versioned
                .then(|| self.inner.file_version(path))
                .flatten()
        }
        fn file_size(&self, path: &Path) -> Option<u64> {
            self.inner.file_size(path)
        }
        fn read_text(&self, path: &Path) -> Result<Arc<str>, InputError> {
            let text = self.inner.read_text(path)?;
            if self.first.swap(false, Ordering::AcqRel) {
                self.entered.wait();
                self.release.wait();
            }
            Ok(text)
        }
        fn read_dir_page(
            &self,
            path: &Path,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.inner.read_dir_page(path, limit, after)
        }
    }

    #[test]
    fn invalidated_read_flight_rejects_old_bytes_and_retries_without_poisoning() {
        for observed in [false, true] {
            let io = Arc::new(MemLoaderIo::default());
            io.add_file(FILE, SOURCE);
            let blocked = Arc::new(BlockedIo {
                inner: io.clone(),
                entered: std::sync::Barrier::new(2),
                release: std::sync::Barrier::new(2),
                first: AtomicBool::new(true),
                versioned: !observed,
            });
            let shared = Arc::new(if observed {
                SharedInputs::observed(blocked.clone(), 128)
            } else {
                SharedInputs::new(blocked.clone(), 128)
            });
            std::thread::scope(|scope| {
                let task = scope.spawn(|| shared.read_file_text(Path::new(FILE)));
                blocked.entered.wait();
                let during = shared.stats();
                assert_eq!(
                    (during.inflight_reads, during.inflight_read_source_bytes),
                    (1, SOURCE.len())
                );
                assert!(!during.inflight_read_bytes_unavailable);
                assert_eq!(during.cache_owned_bytes, 0);
                shared.invalidate(Path::new("/shared"));
                io.set_text(FILE, "export const changed = 2;");
                blocked.release.wait();
                assert!(task.join().unwrap().is_err());
            });
            assert_eq!(
                shared.read_file_text(Path::new(FILE)).unwrap().text(),
                "export const changed = 2;"
            );
            assert_eq!(shared.stats().inflight_reads, 0);
            assert_eq!(shared.stats().reads, 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn removed_directory_alias_invalidates_its_canonical_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&actual).unwrap();
        std::fs::write(actual.join("file.ets"), SOURCE).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let shared = SharedInputs::observed(Arc::new(FsLoaderIo), 10000);
        let old = shared.read_file_text(&alias.join("file.ets")).unwrap();
        std::fs::remove_file(&alias).unwrap();
        shared.invalidate(&alias);
        let new = shared.read_file_text(&actual.join("file.ets")).unwrap();
        assert!(!old.shares_text_with(&new));
        assert_eq!(shared.stats().reads, 2);
    }
    #[test]
    fn production_surfaces_share_raw_annotation_facts_and_documentation_extraction() {
        use crate::analysis::module_graph::ModuleGraph;
        use crate::analysis::sdk_surface::SdkSurface;
        let (io, shared) = fixture(1_000_000);
        let source = "/** @since 9 */\nexport declare const value: number;\n";
        io.set_text(FILE, source);
        let first = host(&shared, "compatible-9");
        let second = host(&shared, "compatible-12");
        let a = first.snapshot();
        let b = second.snapshot();
        let graph_a = ModuleGraph::new(&a);
        let graph_b = ModuleGraph::new(&b);
        let module_a = graph_a.load(Path::new(FILE)).unwrap();
        let module_b = graph_b.load(Path::new(FILE)).unwrap();
        let surface_a = SdkSurface::new(&a, &graph_a);
        let surface_b = SdkSurface::new(&b, &graph_b);
        let decl_a = surface_a.resolve_name_in(&module_a, "value").unwrap();
        let decl_b = surface_b.resolve_name_in(&module_b, "value").unwrap();
        let facts_a = surface_a.decl_annotations(&decl_a).unwrap();
        let facts_b = surface_b.decl_annotations(&decl_b).unwrap();
        assert!(Arc::ptr_eq(&facts_a, &facts_b));
        assert_eq!(facts_a.since_values(), ["9"]);
        assert_eq!(shared.stats().annotation_extractions, 1);
        assert!(surface_a.decl_docs(&decl_a).is_some());
        assert_eq!(
            shared.stats().annotation_extractions,
            1,
            "documentation reuses raw extraction"
        );
        assert!(shared.stats().externally_retained_annotation_bytes > 0);
        shared.clear();
        assert_eq!(shared.stats().cache_owned_bytes, 0);
        assert_eq!(facts_b.since_values(), ["9"], "pins survive cleanup");
    }
    fn annotations_of(
        host: &AnalysisHost,
        path: &Path,
    ) -> Arc<super::super::sdk_surface::DeclAnnotations> {
        let snapshot = host.snapshot();
        let graph = crate::analysis::module_graph::ModuleGraph::new(&snapshot);
        let module = graph.load(path).unwrap();
        let surface = crate::analysis::sdk_surface::SdkSurface::new(&snapshot, &graph);
        let declaration = surface.resolve_name_in(&module, "value").unwrap();
        surface.decl_annotations(&declaration).unwrap()
    }

    #[test]
    fn equal_local_ids_and_ranges_do_not_mix_physical_versions_modes_or_overlays() {
        let (io, shared) = fixture(1_000_000);
        let other = Path::new("/shared/other/shared.d.ets");
        let source_a = "/** @since 9 */\nexport declare const value: number;\n";
        let source_b = source_a.replace("since 9", "since 8");
        io.set_text(FILE, source_a);
        io.add_file(other, source_b.clone());
        let mut a = host(&shared, "A");
        let b = host_at(&shared, "B", other);
        assert_eq!(
            a.snapshot().file_id_for_path(Path::new(FILE)),
            b.snapshot().file_id_for_path(other)
        );
        let facts_a = annotations_of(&a, Path::new(FILE));
        let facts_b = annotations_of(&b, other);
        assert_eq!(facts_a.since_values(), ["9"]);
        assert_eq!(facts_b.since_values(), ["8"]);
        assert!(!Arc::ptr_eq(&facts_a, &facts_b));
        io.set_text(FILE, &source_b);
        let updated = host(&shared, "changed SDK");
        let facts_updated = annotations_of(&updated, Path::new(FILE));
        assert_eq!(facts_updated.since_values(), ["8"]);
        assert!(!Arc::ptr_eq(&facts_a, &facts_updated));
        assert_eq!(facts_a.since_values(), ["9"]);
        let before = shared.stats().annotation_extractions;
        a.open(crate::text::Document::from_path(
            "file:///shared/sdk/shared.d.ets",
            Path::new(FILE),
            1,
            source_a.replace("since 9", "since 7"),
        ));
        assert_eq!(annotations_of(&a, Path::new(FILE)).since_values(), ["7"]);
        assert_eq!(
            shared.stats().annotation_extractions,
            before,
            "overlay extraction is project private"
        );
        assert!(Arc::ptr_eq(
            &facts_updated,
            &annotations_of(&updated, Path::new(FILE))
        ));
        let text = shared.read_file_text(Path::new(FILE)).unwrap();
        let identity = crate::analysis::sdk_surface::DeclIdentity {
            module: PathBuf::from(FILE),
            path: vec![0],
            kind: crate::syntax::ItemKind::Const,
            name: Some("value".to_owned()),
        };
        let range = crate::text::TextRange::new(
            (source_b.find("export").unwrap() as u32).into(),
            (source_b.len() as u32).into(),
        );
        let holder = shared.annotation_facts();
        let ark = holder.declarations_for_parse(&identity, &text, range, ParseConfig::arkts());
        let typed = holder.declarations_for_parse(
            &identity,
            &text,
            range,
            ParseConfig::typescript().with_api_level(12),
        );
        assert!(
            !Arc::ptr_eq(&ark, &typed),
            "full ParseConfig namespaces raw fact selections"
        );
        assert_eq!(ark.since_values(), typed.since_values());
        shared.clear();
        drop((
            facts_a,
            facts_b,
            facts_updated,
            ark,
            typed,
            a,
            b,
            updated,
            text,
        ));
        assert_eq!(shared.stats().externally_retained_annotation_bytes, 0);
    }

    #[derive(Debug)]
    struct Versionless(Arc<MemLoaderIo>);
    impl LoaderIo for Versionless {
        fn read_text(&self, path: &Path) -> Result<Arc<str>, InputError> {
            self.0.read_text(path)
        }
        fn read_dir_page(
            &self,
            path: &Path,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.0.read_dir_page(path, limit, after)
        }
    }
    #[test]
    fn unknown_provider_versions_never_claim_read_reuse() {
        let io = Arc::new(MemLoaderIo::default());
        io.add_file(FILE, SOURCE);
        let shared = SharedInputs::new(Arc::new(Versionless(io.clone())), 10000);
        let _first = shared.read_file_text(Path::new(FILE)).unwrap();
        let _second = shared.read_file_text(Path::new(FILE)).unwrap();
        assert_eq!((io.text_reads().len(), shared.stats().reads), (2, 2));
        assert_eq!(shared.stats().cache_owned_bytes, 0);
    }
    #[test]
    fn bulk_reads_amortize_metadata_sweeps() {
        let io = Arc::new(MemLoaderIo::default());
        let shared = SharedInputs::new(io.clone(), 1024 * 1024);
        for index in 0..256 {
            let path = PathBuf::from(format!("/bulk/{index}.ets"));
            let source = format!("export const item = {index};");
            io.add_file(&path, &source);
            assert_eq!(shared.read_file_text(&path).unwrap().text(), source);
        }
        let state = shared.state.lock().unwrap();
        assert!(state.prune_runs < 32, "sweeps: {}", state.prune_runs);
        assert!(state.bytes <= shared.payload_budget);
    }

    #[test]
    fn empty_inputs_do_not_retain_unbounded_zero_charge_metadata() {
        let io = Arc::new(MemLoaderIo::default());
        let shared = SharedInputs::new(io.clone(), 1024);
        for index in 0..100 {
            let path = PathBuf::from(format!("/empty/{index}.ets"));
            io.add_file(&path, "");
            assert_eq!(shared.read_file_text(&path).unwrap().text(), "");
        }
        let _ = shared.stats();
        let state = shared.state.lock().unwrap();
        assert!(state.resident.is_empty());
        assert!(state.slots.is_empty());
        assert!(state.aliases.is_empty());
    }
    #[test]
    fn real_files_use_explicit_observations_instead_of_metadata_generation_guesses() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("shared.ets");
        std::fs::write(&file, SOURCE).unwrap();
        assert!(FsLoaderIo.file_version(&file).is_none());
        let shared = SharedInputs::observed(Arc::new(FsLoaderIo), 10000);
        let old = shared.read_file_text(&file).unwrap();
        let same = shared.read_file_text(&file).unwrap();
        assert!(old.shares_text_with(&same));
        std::fs::write(&file, "export const fresh = 2;\n").unwrap();
        assert!(old.shares_text_with(&shared.read_file_text(&file).unwrap()));
        shared.invalidate(&file);
        let fresh = shared.read_file_text(&file).unwrap();
        assert_eq!(fresh.text(), "export const fresh = 2;\n");
        assert_eq!(old.text(), SOURCE);
        assert_eq!(shared.stats().reads, 2);
    }

    #[derive(Debug)]
    struct CanonicalAliases {
        inner: MemLoaderIo,
        lost: AtomicBool,
    }
    impl LoaderIo for CanonicalAliases {
        fn file_version(&self, _: &Path) -> Option<[u8; 32]> {
            self.inner.file_version(Path::new(FILE))
        }
        fn canonical_dir(&self, path: &Path) -> Option<PathBuf> {
            if self.lost.load(Ordering::Acquire) && path == Path::new("/aliases/0") {
                None
            } else {
                Some(PathBuf::from(FILE))
            }
        }
        fn read_text(&self, _: &Path) -> Result<Arc<str>, InputError> {
            self.inner.read_text(Path::new(FILE))
        }
        fn read_dir_page(
            &self,
            path: &Path,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.inner.read_dir_page(path, limit, after)
        }
    }

    #[test]
    fn remembered_aliases_are_bounded_and_a_forgotten_deleted_alias_clears_conservatively() {
        let inner = MemLoaderIo::default();
        inner.add_file(FILE, SOURCE);
        let io = Arc::new(CanonicalAliases {
            inner,
            lost: AtomicBool::new(false),
        });
        let shared = SharedInputs::new(io.clone(), 10000);
        let old = shared.read_file_text(Path::new("/aliases/0")).unwrap();
        for index in 1..=MAX_REMEMBERED_ALIASES {
            shared
                .read_file_text(Path::new(&format!("/aliases/{index}")))
                .unwrap();
        }
        assert_eq!(shared.stats().alias_entries, MAX_REMEMBERED_ALIASES);
        assert_eq!(
            shared.state.lock().unwrap().alias_order.len(),
            MAX_REMEMBERED_ALIASES
        );
        io.lost.store(true, Ordering::Release);
        shared.invalidate(Path::new("/aliases/0"));
        assert_eq!(shared.stats().cache_owned_bytes, 0);
        let fresh = shared.read_file_text(Path::new(FILE)).unwrap();
        assert!(!fresh.shares_text_with(&old));
        assert_eq!(shared.stats().reads, 2);
    }
    #[test]
    fn a_failed_raw_parse_flight_can_be_retried_without_a_poisoned_empty_result() {
        let (_io, shared) = fixture(100000);
        let text = shared.read_file_text(Path::new(FILE)).unwrap();
        let lease = Arc::clone(
            shared
                .state
                .lock()
                .unwrap()
                .slots
                .get(Path::new(FILE))
                .unwrap(),
        );
        let config = ParseConfig::arkts();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            shared.parse(config, &text, || panic!("raw parse flight"))
        }));
        assert!(failed.is_err());
        assert_eq!(shared.stats().inflight_parses, 0);
        let parsed = shared.parse(config, &text, || parse_file_with_config(&text, config));
        let hot = shared.parse(config, &text, || panic!("must reuse successful retry"));
        assert!(Arc::ptr_eq(&parsed, &hot));
        assert_eq!(shared.stats().parses, 1);
        drop(lease);
    }
}
