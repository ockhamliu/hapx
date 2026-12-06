//! A temporary HarmonyOS project and a counting provider.
//!
//! Every shared-host test drives the production discovery, load and query code
//! over this fixture; nothing about the fixture asserts what the host should
//! answer.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use arkts_lsp::{
    base_db::{DirCursor, DirPage, FsLoaderIo, InputError, LoaderIo},
    config::ServerConfig,
    shared_host::SessionCapabilities,
};

/// One temporary project with a two-file import edge.
///
/// `pages/Index.ets` imports `helper` from `common/Util.ets`, so a query in the
/// former proves the host resolves the latter through the snapshot's frozen
/// inputs (the base's disk text, or a connection's overlay).
pub struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
    sdk: PathBuf,
    cache: PathBuf,
}

impl Project {
    pub fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        // Canonical after it exists: macOS `TMPDIR` is behind `/var`, and the
        // fixture must not accidentally test a symlinked spelling.
        let root = root.canonicalize().expect("canonical project root");
        let sdk = temp.path().join("sdk");
        let cache = temp.path().join("cache");
        std::fs::create_dir_all(&sdk).expect("sdk root");
        std::fs::create_dir_all(&cache).expect("cache root");
        let project = Project {
            _temp: temp,
            root,
            sdk,
            cache,
        };
        project.write(
            "build-profile.json5",
            "{\n  \"app\": { \"signingConfigs\": [] },\n  \"modules\": [\n    {\n      \
             \"name\": \"entry\",\n      \"srcPath\": \"./entry\",\n      \"targets\": [\n        \
             { \"name\": \"default\" }\n      ]\n    }\n  ]\n}\n",
        );
        project.write(
            "entry/src/main/module.json5",
            "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \
             \"srcEntry\": \"./ets/pages/Index\",\n  \"deviceTypes\": [\"phone\"]\n}\n",
        );
        project.write(INDEX, &index_source());
        project.write(UTIL, &util_source("helper"));
        // A file inside the project root but outside the module source roots
        // and, in the workspace-scope tests, outside the advertised workspace.
        project.write("outside.ets", "export const outside = 1;\n");
        project
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> ServerConfig {
        ServerConfig::new(self.root.clone(), self.sdk.clone(), self.cache.clone())
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub fn uri(&self, relative: &str) -> String {
        arkts_lsp::text::path_to_uri(&self.path(relative))
    }

    /// Rewrite a file on disk.
    pub fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent directory");
        }
        std::fs::write(path, text).expect("fixture file");
    }

    /// The base disk text of a file.
    pub fn disk_text(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).expect("fixture read")
    }

    /// Write a file below the fixture's SDK root.
    pub fn write_sdk(&self, relative: &str, text: &str) {
        let path = self.sdk.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("sdk parent directory");
        }
        std::fs::write(path, text).expect("sdk file");
    }
}

pub const INDEX: &str = "entry/src/main/ets/pages/Index.ets";
pub const UTIL: &str = "entry/src/main/ets/common/Util.ets";

/// The position of `helper` inside `Index.ets`'s `return helper();` line.
pub fn helper_position() -> lsp_types::Position {
    lsp_types::Position {
        line: 3,
        character: 10,
    }
}

pub fn index_source() -> String {
    "import { helper } from '../common/Util';\n\
     \n\
     export function useHelper(): number {\n\
     \x20 return helper();\n\
     }\n"
    .to_string()
}

pub fn util_source(exported: &str) -> String {
    format!("export function {exported}(): number {{\n  return 1;\n}}\n")
}

/// The connection capabilities a full-sync editor advertises.
pub fn capabilities() -> SessionCapabilities {
    SessionCapabilities {
        workspace_folders: true,
        watched_files: true,
        incremental_changes: true,
    }
}

/// A filesystem provider that counts the text reads and directory pages a load
/// performed, delegating every operation to [`FsLoaderIo`].
///
/// "The base was shared" is then measured at the provider boundary: a second
/// connection resolving the same identity adds no read, while a connection
/// resolving a different configuration does.
#[derive(Debug, Default)]
pub struct CountingIo {
    reads: AtomicUsize,
    pages: AtomicUsize,
    paths: std::sync::Mutex<Vec<PathBuf>>,
}

impl CountingIo {
    pub fn new() -> CountingIo {
        CountingIo::default()
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.reads.store(0, Ordering::SeqCst);
        self.pages.store(0, Ordering::SeqCst);
        self.paths.lock().expect("read path log").clear();
    }

    /// Every text file this provider read since the last [`reset`].
    pub fn recorded(&self) -> Vec<PathBuf> {
        self.paths.lock().expect("read path log").clone()
    }

    /// The source files (`.ets`/`.ts`) read since the last [`reset`].
    ///
    /// A shared base hit may still read manifests, package descriptors and the
    /// SDK surface; it must not read project source text again, which is the
    /// IO boundary the sharing claim is about.
    pub fn source_reads(&self) -> Vec<PathBuf> {
        self.recorded()
            .into_iter()
            .filter(|path| {
                path.extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| matches!(extension, "ets" | "ts"))
            })
            .collect()
    }
}

impl LoaderIo for CountingIo {
    fn file_size(&self, file: &Path) -> Option<u64> {
        FsLoaderIo.file_size(file)
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        FsLoaderIo.canonical_dir(dir)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.paths
            .lock()
            .expect("read path log")
            .push(file.to_path_buf());
        FsLoaderIo.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.pages.fetch_add(1, Ordering::SeqCst);
        FsLoaderIo.read_dir_page(dir, limit, after)
    }
}
