//! Multi-module / multi-package fixtures for the dependency-graph contract
//!
//! # Why a dedicated builder
//!
//! The defect fixes is only observable with **two modules that
//! install one package name at two versions**. A single-module fixture cannot
//! tell a per-module answer from a project-wide first-wins one, and the one
//! assertion that proves the fix — "swap the module declaration order and the
//! answers do not move" — needs a fixture that can swap it. [`DepsFixture`] is
//! that tree: two modules, their own `oh_modules`, the installed package
//! manifests, the locks, and the `build-profile.json5` products/targets.
//!
//! The same table feeds two consumers, exactly like
//! [`SdkFixture`](crate::sdk_fixture):
//!
//! * [`DepsFixture::mem_io`] publishes every file and empty directory into a
//!   [`MemLoaderIo`] rooted at [`PROJECT_ROOT`], so a test can drive the
//!   loader/host without a filesystem;
//! * [`DepsFixture::materialize`] writes the same table into a temporary
//!   directory for the tests that need real discovery, and returns the roots.
//!
//! # The install shapes
//!
//! Constructors name the shape they build, so a test's intent is readable at
//! the call site ([`two_modules_same_package`](DepsFixture::two_modules_same_package),
//! [`types_only_har`](DepsFixture::types_only_har),
//! [`main_and_types`](DepsFixture::main_and_types),
//! [`transitive_package`](DepsFixture::transitive_package),
//! [`lock_diverges_from_manifest`](DepsFixture::lock_diverges_from_manifest),
//! [`product_matrix`](DepsFixture::product_matrix)). All of them install into a
//! plain `<module>/oh_modules/<name>` directory (the shape the reference
//! resolves); no `+`/`@` container is required for a version to be read from the
//! package manifest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::model::ProjectModel;

/// The project root a [`DepsFixture::mem_io`] table is published under.
pub const PROJECT_ROOT: &str = "/w/project";

/// The two modules every fixture declares.
pub const MODULES: [&str; 2] = ["a", "b"];

/// A hermetic project tree with modules, installed packages and locks.
#[derive(Debug, Clone)]
pub struct DepsFixture {
    files: Vec<(String, String)>,
    dirs: Vec<String>,
}

/// A discovered dependency fixture: the project model plus the recording
/// provider over the same tree.
#[derive(Debug)]
pub struct DiscoveredDeps {
    materialized: MaterializedDeps,
    project: Arc<ProjectModel>,
    io: Arc<MemLoaderIo>,
}

impl DiscoveredDeps {
    pub fn project(&self) -> &Arc<ProjectModel> {
        &self.project
    }

    pub fn io(&self) -> &Arc<MemLoaderIo> {
        &self.io
    }

    pub fn project_root(&self) -> &Path {
        self.materialized.project_root()
    }

    pub fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.materialized.path(rel)
    }

    /// An input view over the recording provider.
    pub fn view(&self) -> arkts_lsp::base_db::SeamView<'_> {
        arkts_lsp::base_db::SeamView::new(self.io.as_ref())
    }
}

/// A fixture materialized on disk: the temporary directory owns the tree.
#[derive(Debug)]
pub struct MaterializedDeps {
    dir: tempfile::TempDir,
    project_root: PathBuf,
}

impl MaterializedDeps {
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The temporary directory that owns the tree (dropped with this value).
    pub fn temp_dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.project_root.join(rel)
    }

    pub fn mem_io(&self) -> Arc<MemLoaderIo> {
        let io = Arc::new(MemLoaderIo::new());
        for entry in walk(&self.project_root) {
            let rel = entry
                .strip_prefix(&self.project_root)
                .expect("a walked path is below the root");
            match entry.is_dir() {
                true => {
                    io.add_dir(self.project_root.join(rel));
                }
                false => {
                    let text = std::fs::read_to_string(&entry).unwrap_or_default();
                    io.add_file(self.project_root.join(rel), text);
                }
            }
        }
        io
    }
}

impl DepsFixture {
    /// Two modules that each install `dayjs` at their own version.
    ///
    /// Each copy's `index.d.ts` exports a version-named symbol, so a test can
    /// tell which copy an answer came from without comparing paths only.
    pub fn two_modules_same_package(a_version: &str, b_version: &str) -> DepsFixture {
        let mut fixture = DepsFixture::project();
        for (module, version) in [("a", a_version), ("b", b_version)] {
            fixture.install(
                module,
                "dayjs",
                version,
                &format!(r#"{{ name: "dayjs", version: "{version}", types: "index.d.ts" }}"#),
                &[(
                    "index.d.ts",
                    format!(
                        "export const dayjs_version: string;\nexport const from_{module}: number;\n"
                    ),
                )],
            );
            fixture.declare(module, "dayjs", "^1.11.11");
            fixture.lock(module, "dayjs", version);
        }
        fixture
    }

    /// A HAR whose only entry is `types: Index.d.ets` (the dayjs/`image_operation`
    /// shape found unresolved).
    pub fn types_only_har() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "image_operation",
            "1.0.0",
            r#"{ name: "image_operation", version: "1.0.0", types: "Index.d.ets" }"#,
            &[(
                "Index.d.ets",
                "export declare function cropImage(source: string): string;\n".to_string(),
            )],
        );
        fixture.declare("a", "image_operation", "file:./har/image_operation.har");
        fixture
    }

    /// The dayjs shape: `main` is a runtime
    /// `.js` bundle, `types: index.d.ts` is the analysis entry, and the
    /// declaration ends with `export = dayjs` — a default import must resolve
    /// to that export assignment.
    pub fn dayjs_shape() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "dayjs",
            "1.11.13",
            r#"{ name: "dayjs", version: "1.11.13", main: "dayjs.min.js", types: "index.d.ts" }"#,
            &[
                (
                    "index.d.ts",
                    "declare function dayjs(date?: string): string;\n\
                     declare namespace dayjs {\n  const version: string;\n}\n\
                     export = dayjs;\n"
                        .to_string(),
                ),
                ("dayjs.min.js", "module.exports = {};\n".to_string()),
            ],
        );
        fixture.declare("a", "dayjs", "^1.11.11");
        fixture.lock("a", "dayjs", "1.11.13");
        fixture
    }

    /// The real `image_operation` HAR shape:
    /// `types: Index.d.ets` with no `main`, whose entry re-exports three
    /// symbols from declaration files below `src/main/ets`.
    pub fn image_operation_har() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "image_operation",
            "1.0.0",
            r#"{ name: "image_operation", version: "1.0.0", types: "Index.d.ets" }"#,
            &[
                (
                    "Index.d.ets",
                    "export { cropImage } from './src/main/ets/edit/Index';\n\
                     export { getPixelMapByUri } from './src/main/ets/readAndWrite/Index';\n\
                     export { joinImages } from './src/main/ets/edit/JoinImages';\n"
                        .to_string(),
                ),
                (
                    "src/main/ets/edit/Index.d.ets",
                    "export declare function cropImage(source: string): string;\n".to_string(),
                ),
                (
                    "src/main/ets/readAndWrite/Index.d.ets",
                    "export declare function getPixelMapByUri(uri: string): number;\n".to_string(),
                ),
                (
                    "src/main/ets/edit/JoinImages.d.ets",
                    "export declare function joinImages(first: string, second: string): string;\n"
                        .to_string(),
                ),
            ],
        );
        fixture.declare("a", "image_operation", "file:./har/image_operation.har");
        fixture
    }

    /// `main` (a runtime `.js` bundle) and `types` on one package.
    pub fn main_and_types() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "dayjs",
            "1.11.13",
            r#"{ name: "dayjs", version: "1.11.13", main: "dayjs.min.js", types: "index.d.ts" }"#,
            &[
                (
                    "index.d.ts",
                    "export declare const dayjs: string;\n".to_string(),
                ),
                ("dayjs.min.js", "module.exports = {};\n".to_string()),
            ],
        );
        fixture.declare("a", "dayjs", "^1.11.11");
        fixture.lock("a", "dayjs", "1.11.13");
        fixture
    }

    /// A package that declares its own dependency, installed inside the
    /// package's own `oh_modules` (the transitive shape).
    pub fn transitive_package() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "top",
            "1.0.0",
            r#"{ name: "top", version: "1.0.0", types: "index.d.ts", dependencies: { inner: "2.0.0" } }"#,
            &[("index.d.ts", "export declare const top_api: number;\n".to_string())],
        );
        fixture.declare("a", "top", "1.0.0");
        fixture.lock("a", "top", "1.0.0");
        fixture.project_file(
            "a/oh_modules/top/oh_modules/inner/oh-package.json5",
            r#"{ name: "inner", version: "2.0.0", types: "index.d.ts" }"#,
        );
        fixture.project_file(
            "a/oh_modules/top/oh_modules/inner/index.d.ts",
            "export declare const inner_api: number;\n",
        );
        fixture
    }

    /// The lock resolves a version the manifest constraint does not pin
    /// (`^1.11.11` -> `1.11.13`).
    pub fn lock_diverges_from_manifest() -> DepsFixture {
        let mut fixture = DepsFixture::project();
        fixture.install(
            "a",
            "dayjs",
            "1.11.13",
            r#"{ name: "dayjs", version: "1.11.13", types: "index.d.ts" }"#,
            &[(
                "index.d.ts",
                "export declare const dayjs: string;\n".to_string(),
            )],
        );
        fixture.declare("a", "dayjs", "^1.11.11");
        fixture.lock("a", "dayjs", "1.11.13");
        fixture
    }

    /// One module built by several products, with each product activating its
    /// own target/source set. The products are declared in the given order, so
    /// the first one is the default selection.
    ///
    /// Each entry is `(product, targets)`: `targets` are bound to that product
    /// on module `a`; module `b` keeps a single `default` target bound to the
    /// first product.
    pub fn product_matrix(products: &[(&str, &[&str])]) -> DepsFixture {
        let mut fixture = DepsFixture::project();
        let declared: Vec<String> = products
            .iter()
            .map(|(product, _)| format!("{{ name: \"{product}\" }}"))
            .collect();
        let mut targets: Vec<String> = Vec::new();
        for (product, names) in products {
            for name in *names {
                targets.push(format!(
                    "{{ name: \"{name}\", applyToProducts: [\"{product}\"] }}"
                ));
            }
        }
        fixture.project_file(
            "build-profile.json5",
            format!(
                r#"{{
                    app: {{ products: [{}], buildModeSet: [ {{ name: "debug" }}, {{ name: "release" }} ] }},
                    modules: [
                        {{ name: "a", srcPath: "./a", targets: [{}] }},
                        {{ name: "b", srcPath: "./b", targets: [ {{ name: "default" }} ] }}
                    ],
                    products: [{}]
                }}"#,
                products
                    .iter()
                    .map(|(product, _)| format!("{{ name: \"{product}\" }}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                targets.join(", "),
                declared.join(", ")
            ),
        );
        for (_product, names) in products {
            for name in *names {
                fixture.dir(&format!("a/src/{name}/resources"));
            }
        }
        fixture.dir("b/src/default/resources");
        fixture
    }

    /// Reverse the module declaration order (the identity proof).
    pub fn swap_module_order(&mut self) {
        let profile = self
            .files
            .iter_mut()
            .find(|(path, _)| path == "build-profile.json5")
            .map(|(_, text)| text)
            .expect("every fixture declares a build profile");
        let a = r#"{ name: "a", srcPath: "./a""#;
        let b = r#"{ name: "b", srcPath: "./b""#;
        let a_at = profile.find(a).expect("module a");
        let b_at = profile.find(b).expect("module b");
        if a_at < b_at {
            // Move module `b`'s entry in front of module `a`'s by swapping the
            // two entry blocks; the rest of the document is untouched.
            let modules = profile_of_modules(profile);
            let reversed = reverse_module_entries(&modules);
            *profile = profile.replace(&modules, &reversed);
        }
    }

    /// The project-level declaration of a module's dependency.
    pub fn declare(&mut self, module: &str, name: &str, constraint: &str) {
        let path = format!("{module}/oh-package.json5");
        let text = self
            .files
            .iter()
            .find(|(candidate, _)| candidate == &path)
            .map(|(_, text)| text.clone())
            .unwrap_or_else(|| format!(r#"{{ name: "{module}", version: "1.0.0" }}"#));
        let updated = if text.contains("dependencies:") {
            // Append to the existing list (one dependency per call site).
            text.replacen(
                "dependencies: {",
                &format!("dependencies: {{ \"{name}\": \"{constraint}\","),
                1,
            )
        } else {
            text.replacen(
                "}",
                &format!(", dependencies: {{ \"{name}\": \"{constraint}\" }} }}"),
                1,
            )
        };
        self.project_file(&path, updated);
    }

    /// The module's `.ohpm` lock resolving `name`.
    pub fn lock(&mut self, module: &str, name: &str, version: &str) {
        self.project_file(
            &format!("{module}/oh_modules/.ohpm/lock.json5"),
            format!(
                r#"{{ lockVersion: "1.0", modules: {{ ".": {{ name: "{module}" }} }}, packages: {{ "{name}": {{ version: "{version}" }} }} }}"#
            ),
        );
    }

    /// Install `name` into `module`'s `oh_modules`, with its manifest and files.
    pub fn install(
        &mut self,
        module: &str,
        name: &str,
        _version: &str,
        manifest: &str,
        files: &[(&str, String)],
    ) {
        let root = format!("{module}/oh_modules/{name}");
        self.project_file(&format!("{root}/oh-package.json5"), manifest);
        for (rel, text) in files {
            self.project_file(&format!("{root}/{rel}"), text);
        }
    }

    /// Remove an installed package's directory and every file below it.
    pub fn uninstall(&mut self, module: &str, name: &str) {
        let root = format!("{module}/oh_modules/{name}/");
        self.files.retain(|(path, _)| !path.starts_with(&root));
        self.dirs.retain(|path| !path.starts_with(&root));
    }

    /// Remove one empty-directory entry (the tree is materialized from the
    /// remaining table).
    pub fn remove_dir(&mut self, rel: &str) {
        self.dirs.retain(|path| path != rel);
    }

    /// Remove one project file (and any empty-directory entry below it).
    pub fn remove_file(&mut self, rel: &str) {
        self.files.retain(|(path, _)| path != rel);
        let prefix = format!("{rel}/");
        self.dirs.retain(|path| !path.starts_with(&prefix));
    }

    /// Add one project file.
    pub fn project_file(&mut self, rel: &str, text: impl Into<String>) {
        let text = text.into();
        match self.files.iter_mut().find(|(path, _)| path == rel) {
            Some(entry) => entry.1 = text,
            None => self.files.push((rel.to_string(), text)),
        }
    }

    /// Add one empty directory (a listing a package scan must see).
    pub fn dir(&mut self, rel: &str) {
        if !self.dirs.iter().any(|path| path == rel) {
            self.dirs.push(rel.to_string());
        }
    }

    /// Publish the table into a recording in-memory provider.
    pub fn mem_io(&self) -> Arc<MemLoaderIo> {
        self.mem_io_at(Path::new(PROJECT_ROOT))
    }

    /// [`mem_io`](Self::mem_io) at an explicit project root: the paths a host
    /// test's [`ProjectModel`](arkts_lsp::project::model::ProjectModel) names.
    pub fn mem_io_at(&self, root: &Path) -> Arc<MemLoaderIo> {
        let io = Arc::new(MemLoaderIo::new());
        for dir in &self.dirs {
            io.add_dir(root.join(dir));
        }
        for (rel, text) in &self.files {
            io.add_file(root.join(rel), text.clone());
        }
        io
    }

    /// Materialize the tree, discover it, and publish the same table into a
    /// recording provider rooted at the materialized project.
    ///
    /// The model's manifests come from disk (discovery always reads them
    /// there) while every subsequent loader/host read is served and counted by
    /// the provider — the shape `SdkFixture::materialize` established. The
    /// returned value owns the temporary directory, so the tree outlives every
    /// path the model and the provider hold.
    pub fn discover(&self) -> DiscoveredDeps {
        let materialized = self
            .materialize()
            .expect("materialize the dependency fixture");
        let project = ProjectModel::discover(materialized.project_root())
            .expect("the dependency fixture is a valid project");
        let io = self.mem_io_at(materialized.project_root());
        DiscoveredDeps {
            materialized,
            project: Arc::new(project),
            io,
        }
    }

    /// One fixture file's text, by project-relative path.
    pub fn file(&self, rel: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|(path, _)| path == rel)
            .map(|(_, text)| text.as_str())
    }

    /// The fixture's files (project-relative path, text), in insertion order.
    pub fn files(&self) -> &[(String, String)] {
        &self.files
    }

    /// The empty directories the table declares.
    pub fn empty_dirs(&self) -> &[String] {
        &self.dirs
    }

    /// The project root the in-memory provider uses.
    pub fn project_root(&self) -> &Path {
        Path::new(PROJECT_ROOT)
    }

    /// Write the table into a fresh temporary directory.
    pub fn materialize(&self) -> std::io::Result<MaterializedDeps> {
        let dir = tempfile::tempdir()?;
        let project_root = dir.path().join("project");
        for path in &self.dirs {
            std::fs::create_dir_all(project_root.join(path))?;
        }
        for (rel, text) in &self.files {
            let path = project_root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, text)?;
        }
        Ok(MaterializedDeps { dir, project_root })
    }

    /// A minimal two-module project (the base every constructor extends).
    pub fn project() -> DepsFixture {
        let mut fixture = DepsFixture {
            files: Vec::new(),
            dirs: Vec::new(),
        };
        fixture.project_file(
            "build-profile.json5",
            r#"{
                app: { products: [ { name: "default" } ], buildModeSet: [ { name: "debug" }, { name: "release" } ] },
                modules: [
                    { name: "a", srcPath: "./a", targets: [ { name: "default" } ] },
                    { name: "b", srcPath: "./b", targets: [ { name: "default" } ] }
                ],
                products: [ { name: "default" } ]
            }"#,
        );
        fixture.project_file(
            "AppScope/app.json5",
            r#"{ app: { bundleName: "com.example.deps", versionCode: 1, versionName: "1.0.0" } }"#,
        );
        for module in MODULES {
            fixture.project_file(
                &format!("{module}/src/main/module.json5"),
                format!(r#"{{ module: {{ name: "{module}", type: "har" }} }}"#),
            );
            fixture.project_file(
                &format!("{module}/oh-package.json5"),
                format!(r#"{{ name: "@app/{module}", version: "1.0.0" }}"#),
            );
            fixture.project_file(
                &format!("{module}/src/main/ets/pages/Index.ets"),
                "export const page: number = 1;\n",
            );
            fixture.project_file(
                &format!("{module}/src/main/resources/base/element/string.json"),
                r#"{ "string": [] }"#,
            );
            fixture.dir(&format!("{module}/oh_modules"));
        }
        fixture
    }
}

/// The `modules: [...]` array text of a build profile (balanced brackets).
fn profile_of_modules(profile: &str) -> String {
    let start = profile.find("modules:").expect("a modules key") + "modules:".len();
    let bytes = profile.as_bytes();
    let mut depth = 0usize;
    let mut opened = false;
    for (offset, byte) in bytes[start..].iter().enumerate() {
        match byte {
            b'[' => {
                depth += 1;
                opened = true;
            }
            b']' => {
                depth -= 1;
                if opened && depth == 0 {
                    return profile[start..start + offset + 1].trim().to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced modules array");
}

/// Reverse the top-level object entries of a `modules: [...]` array.
///
/// Entries are split at depth-zero commas, so a nested target list or
/// dependency list stays with its module; the result keeps the same JSON5
/// spelling.
fn reverse_module_entries(modules: &str) -> String {
    let inner = modules
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .expect("a modules array");
    let mut entries: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for character in inner.chars() {
        match character {
            '{' | '[' => {
                depth += 1;
                current.push(character);
            }
            '}' | ']' => {
                depth -= 1;
                current.push(character);
            }
            ',' if depth == 0 => {
                if !current.trim().is_empty() {
                    entries.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        entries.push(current.trim().to_string());
    }
    entries.reverse();
    format!(
        "[\n                    {}\n                ]",
        entries.join(",\n                    ")
    )
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path.clone());
                out.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}
