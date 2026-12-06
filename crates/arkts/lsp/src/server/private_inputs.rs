//! Connection-wide admission for active input payloads; this is not a heap limit.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::base_db::{InputError, LoaderIo, MAX_INPUT_FILE_BYTES};
use crate::text::{FileText, WeakFileText};

/// The budget key for a document URI: the project path when the URI names a
/// file, and the URI itself otherwise (an untitled buffer still holds bytes).
pub(super) fn uri_key(uri: &str) -> PathBuf {
    crate::text::uri_to_path(uri).unwrap_or_else(|| PathBuf::from(uri))
}

#[derive(Debug, serde::Serialize)]
pub(super) struct Stats {
    pub budget_bytes: usize,
    pub active_input_bytes: usize,
    pub reserved_input_bytes: usize,
    pub externally_retained_input_bytes: usize,
    pub refusals: usize,
}

#[derive(Debug, Default)]
struct State {
    bytes: usize,
    reserved: usize,
    refusals: usize,
    observations: HashMap<u64, (WeakFileText, usize)>,
    active_generations: HashMap<u64, usize>,
}

#[derive(Debug)]
pub(super) struct Budget {
    limit: usize,
    state: Mutex<State>,
    /// Providers that cannot report a size reserve the whole per-file cap.
    /// Letting two such reads run together would spend the connection budget
    /// before either payload is known.
    unknown_size_read: Mutex<()>,
}

impl Budget {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            state: Mutex::new(State::default()),
            unknown_size_read: Mutex::new(()),
        })
    }

    pub(super) fn project(self: &Arc<Self>) -> Arc<Lease> {
        Arc::new(Lease {
            budget: self.clone(),
            entries: Mutex::new(HashMap::new()),
        })
    }

    fn resize(
        &self,
        state: &mut State,
        path: &Path,
        old: usize,
        new: usize,
    ) -> Result<(), InputError> {
        let bytes = state.bytes - old;
        let bytes = bytes.saturating_add(new);
        if bytes.saturating_add(state.reserved) > self.limit {
            state.refusals += 1;
            return Err(InputError::unreadable(
                path,
                format!(
                    "workspace active input payload budget {} bytes exhausted; remove a workspace context or close documents, then reload the project",
                    self.limit
                ),
            ));
        }
        state.bytes = bytes;
        Ok(())
    }

    fn unreserve(&self, bytes: usize) {
        let mut state = self.state.lock().expect("private input budget");
        state.reserved -= bytes;
    }

    pub(super) fn stats(&self) -> Stats {
        let mut state = self.state.lock().expect("private input budget");
        state
            .observations
            .retain(|_, (text, _)| text.upgrade().is_some());
        let retained: usize = state
            .observations
            .iter()
            .filter(|(id, _)| !state.active_generations.contains_key(id))
            .map(|(_, (_, bytes))| bytes)
            .sum();
        Stats {
            budget_bytes: self.limit,
            active_input_bytes: state.bytes.saturating_add(state.reserved),
            reserved_input_bytes: state.reserved,
            externally_retained_input_bytes: retained,
            refusals: state.refusals,
        }
    }
}

#[derive(Debug)]
pub(super) struct Lease {
    budget: Arc<Budget>,
    entries: Mutex<HashMap<PathBuf, Entry>>,
}

#[derive(Debug)]
struct Entry {
    bytes: usize,
    generation: Option<u64>,
}

impl Lease {
    #[cfg(test)]
    pub(super) fn stats(&self) -> Stats {
        self.budget.stats()
    }

    fn commit(&self, state: &mut State, old: Option<&Entry>, text: Option<&FileText>) {
        if let Some(id) = old.and_then(|entry| entry.generation)
            && let Some(count) = state.active_generations.get_mut(&id)
        {
            *count -= 1;
            if *count == 0 {
                state.active_generations.remove(&id);
            }
        }
        if let Some(text) = text {
            let id = text.generation_identity();
            *state.active_generations.entry(id).or_default() += 1;
            state
                .observations
                .retain(|_, (text, _)| text.upgrade().is_some());
            state
                .observations
                .insert(id, (text.downgrade(), text.len()));
        }
    }

    /// Release entries whose `FileText` generation no longer has a live
    /// owner.
    ///
    /// A project load reads many files while its transaction is being built.
    /// Entries for probes and observations whose returned text has already
    /// been dropped must not consume the next read's admission. Publication
    /// later calls [`retain`](Self::retain) to keep only the final inputs;
    /// this releases dead entries while a large build is still in progress.
    fn release_unretained(&self, entries: &mut HashMap<PathBuf, Entry>, state: &mut State) {
        entries.retain(|_, entry| {
            let live = entry.generation.is_some_and(|id| {
                state
                    .observations
                    .get(&id)
                    .is_some_and(|(text, _)| text.upgrade().is_some())
            });
            if !live {
                state.bytes -= entry.bytes;
                if let Some(id) = entry.generation
                    && let Some(count) = state.active_generations.get_mut(&id)
                {
                    *count -= 1;
                    if *count == 0 {
                        state.active_generations.remove(&id);
                    }
                }
            }
            live
        });
        state
            .observations
            .retain(|_, (text, _)| text.upgrade().is_some());
    }

    /// Count bytes a read is about to allocate, so concurrent reads cannot
    /// oversubscribe the connection between reservation and publication.
    ///
    /// Entries are scanned only under pressure. That is the one point where
    /// reclaiming a released provider result can turn a refusal into a valid
    /// read without making every successful read quadratic in project size.
    fn reserve(&self, path: &Path, requested: usize) -> Result<usize, InputError> {
        let mut entries = self.entries.lock().expect("private input entries");
        let old = entries.get(path).map_or(0, |entry| entry.bytes);
        let reserve = requested.max(old);
        let mut state = self.budget.state.lock().expect("private input budget");
        if state
            .bytes
            .saturating_add(state.reserved)
            .saturating_add(reserve)
            > self.budget.limit
        {
            self.release_unretained(&mut entries, &mut state);
        }
        if state
            .bytes
            .saturating_add(state.reserved)
            .saturating_add(reserve)
            > self.budget.limit
        {
            state.refusals += 1;
            return Err(InputError::unreadable(
                path,
                format!(
                    "workspace active input payload budget {} bytes exhausted; remove a workspace context or close documents, then reload the project",
                    self.budget.limit
                ),
            ));
        }
        state.reserved += reserve;
        Ok(old)
    }

    pub(super) fn admit(&self, path: &Path, text: &FileText) -> Result<(), InputError> {
        let mut entries = self.entries.lock().expect("private input entries");
        let old = entries.get(path);
        let mut state = self.budget.state.lock().expect("private input budget");
        self.budget.resize(
            &mut state,
            path,
            old.map_or(0, |entry| entry.bytes),
            text.len(),
        )?;
        self.commit(&mut state, old, Some(text));
        entries.insert(
            path.to_path_buf(),
            Entry {
                bytes: text.len(),
                generation: Some(text.generation_identity()),
            },
        );
        Ok(())
    }

    pub(super) fn transfer(
        &self,
        source: &Lease,
        old_path: &Path,
        new_path: &Path,
        text: &FileText,
    ) -> Result<(), InputError> {
        if std::ptr::eq(self, source) {
            return self.admit(new_path, text);
        }
        let mut old_entries = source.entries.lock().expect("private input entries");
        let mut entries = self.entries.lock().expect("private input entries");
        let old = old_entries.get(old_path).map_or(0, |entry| entry.bytes);
        let replaced = entries.get(new_path).map_or(0, |entry| entry.bytes);
        let mut state = self.budget.state.lock().expect("private input budget");
        self.budget
            .resize(&mut state, new_path, old + replaced, text.len())?;
        self.commit(&mut state, old_entries.get(old_path), None);
        self.commit(&mut state, entries.get(new_path), Some(text));
        old_entries.remove(old_path);
        entries.insert(
            new_path.to_path_buf(),
            Entry {
                bytes: text.len(),
                generation: Some(text.generation_identity()),
            },
        );
        Ok(())
    }

    pub(super) fn retain(&self, paths: &[PathBuf]) {
        let paths: std::collections::HashSet<_> = paths.iter().collect();
        let mut entries = self.entries.lock().expect("private input entries");
        let mut state = self.budget.state.lock().expect("private input budget");
        entries.retain(|path, entry| {
            if paths.contains(path) {
                true
            } else {
                state.bytes -= entry.bytes;
                self.commit(&mut state, Some(entry), None);
                false
            }
        });
    }

    pub(super) fn remove(&self, path: &Path) {
        let mut entries = self.entries.lock().expect("private input entries");
        let mut state = self.budget.state.lock().expect("private input budget");
        entries.retain(|key, entry| {
            if key.starts_with(path) {
                state.bytes -= entry.bytes;
                self.commit(&mut state, Some(entry), None);
                false
            } else {
                true
            }
        });
    }

    pub(super) fn read(&self, io: &dyn LoaderIo, path: &Path) -> Result<FileText, InputError> {
        let sized = io
            .file_size(path)
            .and_then(|bytes| usize::try_from(bytes).ok());
        let _unknown_size_read = sized.is_none().then(|| {
            self.budget
                .unknown_size_read
                .lock()
                .expect("unknown size gate")
        });
        let requested = sized.unwrap_or(MAX_INPUT_FILE_BYTES as usize);
        // The provider read can block on a gate or slow disk; no lock may be
        // held across it, or an unrelated document edit would wait for I/O.
        let old = self.reserve(path, requested)?;
        let reserve = requested.max(old);
        match io.read_file_text(path) {
            Ok(text) => {
                let mut entries = self.entries.lock().expect("private input entries");
                let current = entries.get(path).map_or(0, |entry| entry.bytes);
                let mut state = self.budget.state.lock().expect("private input budget");
                state.reserved -= reserve;
                self.budget.resize(&mut state, path, current, text.len())?;
                self.commit(&mut state, entries.get(path), Some(&text));
                entries.insert(
                    path.to_path_buf(),
                    Entry {
                        bytes: text.len(),
                        generation: Some(text.generation_identity()),
                    },
                );
                Ok(text)
            }
            Err(error) => {
                self.budget.unreserve(reserve);
                Err(error)
            }
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let entries = self.entries.lock().expect("private input entries");
        let mut state = self.budget.state.lock().expect("private input budget");
        for entry in entries.values() {
            state.bytes -= entry.bytes;
            self.commit(&mut state, Some(entry), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{DirCursor, DirPage};
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    #[derive(Debug)]
    struct Files {
        size: Option<u64>,
        result: Result<Arc<str>, InputError>,
        barrier: Option<Arc<Barrier>>,
    }
    impl LoaderIo for Files {
        fn file_size(&self, _: &Path) -> Option<u64> {
            self.size
        }
        fn read_text(&self, _: &Path) -> Result<Arc<str>, InputError> {
            if let Some(barrier) = &self.barrier {
                barrier.wait();
                barrier.wait();
            }
            self.result.clone()
        }
        fn read_dir_page(
            &self,
            path: &Path,
            _: usize,
            _: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            Err(InputError::not_found(path))
        }
    }

    #[derive(Debug)]
    struct UnknownSizeFiles {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        text: Arc<str>,
    }

    impl LoaderIo for UnknownSizeFiles {
        fn read_text(&self, _: &Path) -> Result<Arc<str>, InputError> {
            self.entered.send(()).expect("the read is observed");
            self.release
                .lock()
                .expect("the read release")
                .recv()
                .expect("the read is released");
            Ok(self.text.clone())
        }

        fn read_dir_page(
            &self,
            path: &Path,
            _: usize,
            _: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            Err(InputError::not_found(path))
        }
    }

    #[test]
    fn exact_boundary_replacements_deletion_and_old_pins_are_accounted_separately() {
        let budget = Budget::new(6);
        let a = budget.project();
        let b = budget.project();
        let path = Path::new("/a");
        let old = FileText::from_shared(Arc::from("123456"));
        a.admit(path, &old).unwrap();
        assert_eq!(budget.stats().active_input_bytes, 6);
        assert!(b.admit(Path::new("/b"), &old).is_err());
        let fresh = FileText::from_shared(Arc::from("12"));
        a.admit(path, &fresh).unwrap();
        assert_eq!(budget.stats().active_input_bytes, 2);
        assert_eq!(budget.stats().externally_retained_input_bytes, 6);
        b.admit(Path::new("/b"), &fresh).unwrap();
        assert_eq!(budget.stats().active_input_bytes, 4);
        a.remove(path);
        assert_eq!(budget.stats().active_input_bytes, 2);
        drop(b);
        assert_eq!(budget.stats().active_input_bytes, 0);
        assert_eq!(budget.stats().externally_retained_input_bytes, 8);
        drop((old, fresh));
        assert_eq!(budget.stats().externally_retained_input_bytes, 0);
    }

    #[test]
    fn failed_unknown_and_growing_reads_restore_the_previous_charge() {
        let budget = Budget::new(4);
        let lease = budget.project();
        let path = Path::new("/p");
        let before = FileText::from_shared(Arc::from("123"));
        lease.admit(path, &before).unwrap();
        for files in [
            Files {
                size: Some(2),
                result: Err(InputError::not_found(path)),
                barrier: None,
            },
            Files {
                size: Some(2),
                result: Ok(Arc::from("12345")),
                barrier: None,
            },
            Files {
                size: None,
                result: Ok(Arc::from("1")),
                barrier: None,
            },
        ] {
            assert!(lease.read(&files, path).is_err());
            assert_eq!(budget.stats().active_input_bytes, 3);
        }
        lease.retain(&[]);
        assert_eq!(budget.stats().active_input_bytes, 0);
        assert_eq!(&*before, "123");
    }

    #[test]
    fn completing_a_read_does_not_commit_another_reads_reservation() {
        let budget = Budget::new(6);
        let a = budget.project();
        let b = budget.project();
        let barrier = Arc::new(Barrier::new(2));
        let files = Files {
            size: Some(4),
            result: Ok(Arc::from("1234")),
            barrier: Some(barrier.clone()),
        };
        let (during, pinned) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| a.read(&files, Path::new("/a")));
            barrier.wait();
            let second = b.read(
                &Files {
                    size: Some(2),
                    result: Ok(Arc::from("56")),
                    barrier: None,
                },
                Path::new("/b"),
            );
            let during = budget.stats();
            barrier.wait();
            (during, (worker.join().unwrap(), second))
        });
        assert_eq!(during.reserved_input_bytes, 4);
        assert_eq!(during.active_input_bytes, 6);
        let (first, second) = pinned;
        assert!(first.is_ok());
        assert!(second.is_ok());
        assert_eq!(budget.stats().active_input_bytes, 6);
        drop((a, b));
        assert_eq!(budget.stats().active_input_bytes, 0);
    }

    #[test]
    fn concurrent_project_read_reservations_cannot_oversubscribe_the_connection() {
        let budget = Budget::new(4);
        let a = budget.project();
        let b = budget.project();
        let barrier = Arc::new(Barrier::new(2));
        let worker_barrier = barrier.clone();
        let worker = std::thread::spawn(move || {
            a.read(
                &Files {
                    size: Some(4),
                    result: Ok(Arc::from("1234")),
                    barrier: Some(worker_barrier),
                },
                Path::new("/a"),
            )
        });
        barrier.wait();
        assert_eq!(budget.stats().active_input_bytes, 4);
        assert!(
            b.read(
                &Files {
                    size: Some(4),
                    result: Ok(Arc::from("5678")),
                    barrier: None
                },
                Path::new("/b")
            )
            .is_err()
        );
        barrier.wait();
        let pinned = worker.join().unwrap().unwrap();
        assert_eq!(budget.stats().active_input_bytes, 0);
        assert_eq!(budget.stats().externally_retained_input_bytes, 4);
        drop(pinned);
        assert_eq!(budget.stats().externally_retained_input_bytes, 0);
    }

    #[test]
    fn a_released_read_does_not_spend_the_next_reads_admission() {
        let budget = Budget::new(4);
        let lease = budget.project();
        let first = lease
            .read(
                &Files {
                    size: Some(4),
                    result: Ok(Arc::from("1234")),
                    barrier: None,
                },
                Path::new("/first"),
            )
            .expect("the first file fits");
        drop(first);

        let second = lease
            .read(
                &Files {
                    size: Some(4),
                    result: Ok(Arc::from("5678")),
                    barrier: None,
                },
                Path::new("/second"),
            )
            .expect("the released first read is reclaimed before admission");
        assert_eq!(&*second.shared(), "5678");
        assert_eq!(budget.stats().active_input_bytes, 4);
        assert_eq!(budget.stats().externally_retained_input_bytes, 0);
    }

    #[test]
    fn an_unknown_size_read_holds_the_only_size_agnostic_reservation() {
        let budget = Budget::new(MAX_INPUT_FILE_BYTES as usize + 1);
        let lease = budget.project();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let files = UnknownSizeFiles {
            entered: entered_tx,
            release: Mutex::new(release_rx),
            text: Arc::from("x"),
        };

        let gate = budget.unknown_size_read.lock().expect("the size gate");
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| lease.read(&files, Path::new("/unknown")));
            assert!(
                entered_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "an unknown-size read waits for the reservation gate"
            );
            drop(gate);
            entered_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("the read starts after the gate opens");
            release_tx.send(()).expect("the read is released");
            assert!(worker.join().unwrap().is_ok());
        });
    }
}
