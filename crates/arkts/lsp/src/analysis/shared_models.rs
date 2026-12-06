//! Process-owned immutable SDK load data shared by workspace contexts.
//!
//! The holder caches the raw [`SdkModel`] of one physical SDK tree: its
//! declaration roots, package names, ambient name index, compile SDK level and
//! device capability map. A model is a pure function of the SDK tree's listings
//! and file contents, so projects that selected the same installed SDK may read
//! one model instead of re-scanning and re-indexing it per project.
//!
//! What is **not** in the key, and must not be: product, target, device set,
//! compatible/compile/target SDK selection, build options, language mode,
//! module dependencies or any local `FileId`/revision. Those belong to the
//! project's effective context and its filtered surface; this holder stores the
//! unfiltered facts only. Two projects with different products therefore share
//! this model and still compute their own filtering answers from it.
//!
//! The key is the configured SDK root spelling, its physical spelling, the
//! caller's isolation boundary (a project root when the SDK lives inside it)
//! and the [`SharedInputs`] observation generation for that root. The
//! generation changes on watcher/reload invalidation, so a model loaded before
//! the observation can never be returned after it. A symlinked alias with a
//! different configured spelling deliberately does not share a model: the
//! model records the paths it was discovered with, and its ownership answers
//! must stay those of the consumer that asked.
//!
//! Ownership is reference-counted, not cache-owned: entries are weak and the
//! projects/snapshots hold the only strong references. Dropping the last
//! consumer releases the model; there is no unbounded strong cache and no
//! process-wide retention to account against a byte budget. The only strong
//! allocation during a concurrent load is the in-flight model, single-flighted
//! per key. A root that did not exist is returned but **not** cached, so
//! creating it later can be observed without an explicit invalidation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};

use crate::base_db::{LoaderIo, path_key};
use crate::resolution::sdk::SdkModel;

use super::shared_inputs::SharedInputs;

/// Weak-cache bookkeeping for process-owned SDK models.
///
/// `entries` is the number of live weak slots, `live_models` the distinct
/// models a consumer still holds, `retained_model_bytes` a conservative
/// estimate of what those models pin, and `loads`/`hits`/`misses` count actual
/// `SdkModel::load` calls and their reuse. The holder itself owns no strong
/// model bytes, so this is reported as pinned rather than cache-owned.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct SharedSdkStats {
    pub entries: usize,
    pub live_models: usize,
    /// Estimated payload of the live models: root/package/declaration/ambient/
    /// device strings plus one fixed record overhead each. Map, allocator and
    /// index overhead are not a claimed heap bound, and the models are pinned
    /// by projects/snapshots rather than owned by this cache.
    pub retained_model_bytes: usize,
    pub loads: usize,
    pub hits: usize,
    pub misses: usize,
    pub abandoned_flights: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ModelKey {
    /// The spelling the project configured. A model records this root, so two
    /// different spellings of the same tree must not share it.
    configured_root: PathBuf,
    /// The provider's canonical spelling, when it can answer one. This makes
    /// an unchanged physical tree keep one key across equivalent spellings of
    /// its *own* configured path (for example `//sdk` and `/sdk`).
    physical_root: PathBuf,
    /// A project root when the SDK tree lives inside it: the project's
    /// boundary view may hide nested projects, so that view is part of the key.
    isolation: Option<PathBuf>,
    /// [`SharedInputs::generation_for`] at the start of this load.
    generation: u64,
}

#[derive(Debug)]
enum FlightOutcome {
    Pending,
    Ready(Arc<SdkModel>),
    Abandoned,
}

#[derive(Debug)]
struct Flight {
    outcome: Mutex<FlightOutcome>,
    ready: Condvar,
}

impl Flight {
    fn new() -> Flight {
        Flight {
            outcome: Mutex::new(FlightOutcome::Pending),
            ready: Condvar::new(),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<ModelKey, Weak<SdkModel>>,
    flights: HashMap<ModelKey, Arc<Flight>>,
    loads: usize,
    hits: usize,
    misses: usize,
    abandoned_flights: usize,
}

/// One workspace's process-owned SDK model cache. The same holder must wrap the
/// workspace's one [`SharedInputs`]; generations are read from that owner.
#[derive(Debug)]
pub struct SharedSdkModels {
    inputs: Arc<SharedInputs>,
    state: Mutex<State>,
}

impl SharedSdkModels {
    pub fn new(inputs: Arc<SharedInputs>) -> SharedSdkModels {
        SharedSdkModels {
            inputs,
            state: Mutex::new(State::default()),
        }
    }

    /// Return the raw model for `root`, loading it once per key.
    ///
    /// `io` is the caller's project boundary view. The cache never stores
    /// overlay, project or filtered state, so the returned model may be pinned
    /// by several projects and their snapshots at once.
    pub fn load(&self, io: &dyn LoaderIo, root: &Path, isolation: Option<&Path>) -> Arc<SdkModel> {
        let generation = self.inputs.generation_for(root);
        let configured_root = path_key(root);
        let physical_root = io
            .canonical_dir(root)
            .unwrap_or_else(|| configured_root.clone());
        let key = ModelKey {
            configured_root,
            physical_root,
            isolation: isolation.map(path_key),
            generation,
        };
        loop {
            let (waiter, leader) = {
                let mut state = self.state.lock().expect("shared SDK models state");
                state.entries.retain(|_, model| model.strong_count() > 0);
                if let Some(model) = state.entries.get(&key).and_then(Weak::upgrade) {
                    state.hits += 1;
                    return model;
                }
                if let Some(flight) = state.flights.get(&key) {
                    (Some(Arc::clone(flight)), None)
                } else {
                    let flight = Arc::new(Flight::new());
                    state.flights.insert(key.clone(), Arc::clone(&flight));
                    state.misses += 1;
                    (None, Some(flight))
                }
            };
            if let Some(flight) = leader {
                return self.lead(io, root, key, flight);
            }
            let Some(flight) = waiter else {
                continue;
            };
            let mut outcome = flight.outcome.lock().expect("shared SDK flight");
            loop {
                match &*outcome {
                    FlightOutcome::Ready(model) => {
                        let model = Arc::clone(model);
                        drop(outcome);
                        self.state.lock().expect("shared SDK models state").hits += 1;
                        return model;
                    }
                    FlightOutcome::Abandoned => break,
                    FlightOutcome::Pending => {
                        outcome = flight.ready.wait(outcome).expect("shared SDK flight");
                    }
                }
            }
        }
    }

    fn lead(
        &self,
        io: &dyn LoaderIo,
        root: &Path,
        key: ModelKey,
        flight: Arc<Flight>,
    ) -> Arc<SdkModel> {
        let mut leader = Leader {
            models: self,
            key,
            flight: Arc::clone(&flight),
            installed: false,
        };
        let model = Arc::new(SdkModel::load(io, root.to_path_buf()));
        {
            let mut outcome = flight.outcome.lock().expect("shared SDK flight");
            *outcome = FlightOutcome::Ready(Arc::clone(&model));
            flight.ready.notify_all();
        }
        leader.installed = true;
        let mut state = self.state.lock().expect("shared SDK models state");
        state.flights.remove(&leader.key);
        state.loads += 1;
        // A missing root is not an observed SDK tree: do not turn one failed
        // look into a permanent negative answer. An existing (possibly empty)
        // root is an observation and is cached until invalidation.
        if model.root_is_dir() {
            state
                .entries
                .insert(leader.key.clone(), Arc::downgrade(&model));
        }
        state.entries.retain(|_, model| model.strong_count() > 0);
        drop(state);
        model
    }

    pub fn stats(&self) -> SharedSdkStats {
        let mut state = self.state.lock().expect("shared SDK models state");
        state.entries.retain(|_, model| model.strong_count() > 0);
        let mut seen = std::collections::HashSet::new();
        let mut live_models = 0;
        let mut retained_model_bytes = 0;
        for model in state.entries.values().filter_map(Weak::upgrade) {
            if seen.insert(Arc::as_ptr(&model)) {
                live_models += 1;
                retained_model_bytes += estimated_bytes(&model);
            }
        }
        SharedSdkStats {
            entries: state.entries.len(),
            live_models,
            retained_model_bytes,
            loads: state.loads,
            hits: state.hits,
            misses: state.misses,
            abandoned_flights: state.abandoned_flights,
        }
    }
}

/// A conservative payload estimate for the live model. It counts the strings
/// the model retains, not map/allocator overhead or the parsed declaration
/// trees hosts derive per request.
fn estimated_bytes(model: &SdkModel) -> usize {
    let mut bytes = model.root.as_os_str().len() + model.identity().len();
    bytes += model
        .packages()
        .iter()
        .map(|name| name.len() + 32)
        .sum::<usize>();
    bytes += model
        .declaration_roots()
        .iter()
        .map(|root| root.as_os_str().len() + 32)
        .sum::<usize>();
    bytes += model
        .ambient_index()
        .names()
        .iter()
        .map(|name| name.len() + 32)
        .sum::<usize>();
    bytes += model
        .device_capabilities()
        .names()
        .map(|name| name.len() + 32)
        .sum::<usize>();
    bytes + 256
}

/// Removes an in-flight loader that panicked and wakes its waiters so they can
/// retry. A successful leader marks `installed` before this drop runs.
struct Leader<'a> {
    models: &'a SharedSdkModels,
    key: ModelKey,
    flight: Arc<Flight>,
    installed: bool,
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        if self.installed {
            return;
        }
        {
            let mut outcome = self.flight.outcome.lock().expect("shared SDK flight");
            if matches!(*outcome, FlightOutcome::Pending) {
                *outcome = FlightOutcome::Abandoned;
                self.flight.ready.notify_all();
            }
        }
        let mut state = self.models.state.lock().expect("shared SDK models state");
        if state
            .flights
            .get(&self.key)
            .is_some_and(|flight| Arc::ptr_eq(flight, &self.flight))
        {
            state.flights.remove(&self.key);
        }
        state.abandoned_flights += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::MemLoaderIo;

    const API_FILE: &str = "/sdk/default/openharmony/ets/api/@ohos.example.d.ts";
    const WIDGET_FILE: &str = "/sdk/default/openharmony/ets/component/widget.d.ts";
    const API_SOURCE: &str = "export declare const example: number;\n";
    const WIDGET_SOURCE: &str = "declare const Widget: number;\n";

    fn fixture() -> (Arc<MemLoaderIo>, Arc<SharedInputs>, SharedSdkModels) {
        let io = Arc::new(MemLoaderIo::default());
        io.add_file(API_FILE, API_SOURCE)
            .add_file(WIDGET_FILE, WIDGET_SOURCE);
        let inputs = Arc::new(SharedInputs::new(io.clone(), 1_000_000));
        let models = SharedSdkModels::new(inputs.clone());
        (io, inputs, models)
    }

    #[test]
    fn two_projects_share_one_raw_sdk_model_and_one_load() {
        let (io, _inputs, models) = fixture();
        let first = models.load(io.as_ref(), Path::new("/sdk"), None);
        assert!(first.is_available());
        assert!(first.ambient_index().get("Widget").is_some());
        let reads_after_first = io.read_count();
        io.clear_log();

        let second = models.load(io.as_ref(), Path::new("/sdk"), None);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(io.read_count(), 0, "a hit must not scan the SDK again");
        assert!(reads_after_first > 0);
        let stats = models.stats();
        assert_eq!((stats.loads, stats.hits, stats.misses), (1, 1, 1));
        assert_eq!((stats.entries, stats.live_models), (1, 1));
        assert!(stats.retained_model_bytes > 0);
    }

    #[test]
    fn different_roots_and_isolation_boundaries_do_not_share() {
        let (io, _inputs, models) = fixture();
        let first = models.load(io.as_ref(), Path::new("/sdk"), None);
        let isolated = models.load(io.as_ref(), Path::new("/sdk"), Some(Path::new("/a")));
        assert!(!Arc::ptr_eq(&first, &isolated));
        assert!(Arc::ptr_eq(
            &isolated,
            &models.load(io.as_ref(), Path::new("/sdk"), Some(Path::new("/a")))
        ));

        io.add_file(
            "/other/default/openharmony/ets/api/@ohos.example.d.ts",
            API_SOURCE,
        );
        let other = models.load(io.as_ref(), Path::new("/other"), None);
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(models.stats().loads, 3);
    }

    #[test]
    fn invalidation_publishes_a_new_generation_and_old_pins_stay_immutable() {
        let (io, inputs, models) = fixture();
        let old = models.load(io.as_ref(), Path::new("/sdk"), None);
        assert!(old.ambient_index().get("Widget").is_some());

        assert!(io.set_text(WIDGET_FILE, "declare const Gadget: number;\n"));
        inputs.invalidate(Path::new(WIDGET_FILE));
        let new = models.load(io.as_ref(), Path::new("/sdk"), None);
        assert!(!Arc::ptr_eq(&old, &new));
        assert!(new.ambient_index().get("Gadget").is_some());
        assert!(new.ambient_index().get("Widget").is_none());
        assert!(
            old.ambient_index().get("Widget").is_some(),
            "an old snapshot keeps the model it pinned"
        );
        assert_eq!(models.stats().loads, 2);
    }

    #[test]
    fn a_missing_root_is_not_cached_and_recovers_without_invalidation() {
        let (io, _inputs, models) = fixture();
        let missing = models.load(io.as_ref(), Path::new("/missing/sdk"), None);
        assert!(!missing.root_is_dir());
        assert_eq!(models.stats().entries, 0);

        io.add_file(
            "/missing/sdk/default/openharmony/ets/api/@ohos.example.d.ts",
            API_SOURCE,
        );
        let recovered = models.load(io.as_ref(), Path::new("/missing/sdk"), None);
        assert!(recovered.root_is_dir());
        assert!(!Arc::ptr_eq(&missing, &recovered));
        assert_eq!(models.stats().loads, 2);
    }

    #[test]
    fn concurrent_same_key_loads_singleflight() {
        let (io, _inputs, models) = fixture();
        let models = Arc::new(models);
        let loaded = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let models = Arc::clone(&models);
                    let io = Arc::clone(&io);
                    scope.spawn(move || models.load(io.as_ref(), Path::new("/sdk"), None))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("SDK model loader"))
                .collect::<Vec<_>>()
        });
        assert!(loaded.iter().all(|model| Arc::ptr_eq(model, &loaded[0])));
        assert_eq!(models.stats().loads, 1);
    }

    #[cfg(unix)]
    #[test]
    fn configured_alias_spellings_do_not_share_the_model() {
        let dir = tempfile::tempdir().expect("SDK fixture");
        let real = dir.path().join("real");
        let ambient = real.join("default/openharmony/ets/component/ambient.d.ts");
        std::fs::create_dir_all(ambient.parent().expect("component dir")).unwrap();
        std::fs::write(&ambient, "declare const Shared: string;\n").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let inputs = Arc::new(SharedInputs::observed(
            Arc::new(crate::base_db::FsLoaderIo),
            1_000_000,
        ));
        let models = SharedSdkModels::new(inputs);
        let direct = models.load(&crate::base_db::FsLoaderIo, &real, None);
        let through_alias = models.load(&crate::base_db::FsLoaderIo, &alias, None);
        assert!(direct.is_available() && through_alias.is_available());
        assert!(!Arc::ptr_eq(&direct, &through_alias));
        assert_eq!(models.stats().loads, 2);
    }

    #[test]
    fn the_last_consumer_releases_the_model() {
        let (io, _inputs, models) = fixture();
        let model = models.load(io.as_ref(), Path::new("/sdk"), None);
        assert_eq!(models.stats().live_models, 1);
        drop(model);
        let stats = models.stats();
        assert_eq!((stats.entries, stats.live_models), (0, 0));
        assert_eq!(stats.retained_model_bytes, 0);
    }
}
