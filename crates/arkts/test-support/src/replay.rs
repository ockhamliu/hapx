//! Deterministic, HarmonyOS-shaped synthetic corpus for the R2 measurement
//! harness (`docs/arkts-lsp.md`; gap plan §9.22/§9.23).
//!
//! This module is the *single* definition of the synthetic project both
//! consumers measure, so a pinned baseline cannot drift away from the harness
//! that produced it:
//!
//! It lives in the shared harness (see the crate docs for why a `tests/common/`
//! module cannot host it); `examples/replay_bench.rs` and
//! `tests/performance/memory_baseline.rs` both name it directly.
//!
//! # What the corpus is
//!
//! [`CorpusSpec::DEFAULT`] is four modules — one shared `common` HAR and three
//! feature modules — of 64 `.ets` files each (256 files). Every module has a
//! real `src/main/ets` source root and the manifests a DevEco project needs
//! (`build-profile.json5`, `AppScope/app.json5`, per-module `module.json5` and
//! `oh-package.json5`). Files contain interfaces, classes with constructor and
//! method bodies, generics with an interface bound, cross-file and cross-module
//! imports, a `for..of` loop, a template literal, and (every eighth file) an
//! ArkUI `@Entry @Component struct` with a `build()` tree. A deterministic tail
//! of damaged files exercises the four diagnostic families: an unterminated
//! string (lexical), an unclosed function body (syntax), a type mismatch, and
//! an import of a file that does not exist.
//!
//! # Determinism
//!
//! Generation is a pure function of [`CorpusSpec`]: no clock, no randomness, no
//! environment, no network, and no read outside the directory the caller hands
//! [`Corpus::write`]. The same spec produces byte-identical files on every run
//! and every machine, which is what lets the baseline test pin diagnostic
//! counts. It is nevertheless a *synthetic* corpus on one machine: the counts
//! it pins are not a performance promise (see `tests/performance/memory_baseline.rs`).
//!
//! # Edits
//!
//! [`SINGLE_CHAR_EDIT`] and [`BODY_ONLY_EDIT`] are byte-exact edits over that
//! corpus, expressed as "find this anchor once, then replace this byte span".
//! [`TextEditSpec::byte_range`] turns one into a range the LSP change API can
//! carry, and [`lsp_range`] projects it to a UTF-16 [`lsp_types::Range`]; both
//! consumers apply the *same* edit through the *same* host API, so their
//! revision observations are comparable.

use std::fmt::Write as _;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FileId;
use arkts_lsp::text::{LineIndex, TextPosition};

/// How many modules [`CorpusSpec::DEFAULT`] builds.
pub const DEFAULT_MODULES: usize = 4;
/// How many `.ets` files each module of [`CorpusSpec::DEFAULT`] holds.
pub const DEFAULT_FILES_PER_MODULE: usize = 64;
/// How many damaged files [`CorpusSpec::DEFAULT`] plants.
pub const DEFAULT_DAMAGED: usize = 4;

/// The shape of one synthetic project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorpusSpec {
    /// Modules to build; module `0` is the shared `common` HAR, the others are
    /// feature modules that import it.
    pub modules: usize,
    /// `.ets` files per module.
    pub files_per_module: usize,
    /// Damaged files to plant, distributed over the modules.
    pub damaged: usize,
}

impl CorpusSpec {
    /// The default corpus: four modules, 64 files each, four damaged files.
    pub const DEFAULT: CorpusSpec = CorpusSpec {
        modules: DEFAULT_MODULES,
        files_per_module: DEFAULT_FILES_PER_MODULE,
        damaged: DEFAULT_DAMAGED,
    };

    /// How many `.ets` files the corpus holds.
    pub const fn source_file_count(&self) -> usize {
        self.modules * self.files_per_module
    }

    /// Whether the spec can be generated **and** carries the two files the
    /// edit phases need: a module with at least one importable `.ets` file is
    /// not enough, the corpus must also have two undamaged files with bodies.
    pub fn is_valid(&self) -> bool {
        self.modules > 0
            && self.files_per_module > 0
            && self.damaged <= self.source_file_count()
            && self.edit_candidates().len() >= 2
    }

    /// The undamaged files with an editable body, in generation order. The
    /// first two become the corpus' single-character and body-only edit
    /// targets, so a smaller corpus still measures the same two phases.
    pub fn edit_candidates(&self) -> Vec<(usize, usize)> {
        let mut candidates = Vec::new();
        for module in 0..self.modules {
            for index in 1..self.files_per_module {
                if !self.is_damaged(module, index) {
                    candidates.push((module, index));
                }
            }
        }
        candidates
    }

    /// Whether one file carries damage. Damaged slots walk the modules in
    /// order and the file indices backwards, so a spec with fewer damaged
    /// files than modules damages the last file of the first `damaged`
    /// modules and every other file stays intact.
    pub fn is_damaged(&self, module: usize, index: usize) -> bool {
        self.damage_slot(module, index).is_some()
    }

    /// The kind of damage one file carries, if any.
    pub fn damage_at(&self, module: usize, index: usize) -> Option<Damage> {
        self.damage_slot(module, index).map(Damage::for_slot)
    }

    /// The damaged slot one file occupies, if any.
    fn damage_slot(&self, module: usize, index: usize) -> Option<usize> {
        if self.modules == 0 {
            return None;
        }
        (0..self.damaged).find(|slot| {
            slot % self.modules == module
                && self.files_per_module - 1 - (slot / self.modules) == index
        })
    }
}

impl Default for CorpusSpec {
    fn default() -> CorpusSpec {
        CorpusSpec::DEFAULT
    }
}

/// The damage a synthetic file carries, by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// An unterminated string literal (lexical stage).
    UnterminatedString,
    /// A function body whose closing brace never arrives (syntax stage).
    MissingBrace,
    /// A `number` declaration initialized with a string (semantic stage).
    TypeMismatch,
    /// An import of a file that does not exist (resolution stage).
    MissingImport,
}

impl Damage {
    /// The kind planted in the `slot`-th damaged file. Cycled, so a spec with
    /// more damaged files than kinds repeats them deterministically.
    const fn for_slot(slot: usize) -> Damage {
        match slot % 4 {
            0 => Damage::UnterminatedString,
            1 => Damage::MissingBrace,
            2 => Damage::TypeMismatch,
            _ => Damage::MissingImport,
        }
    }
}

/// One generated `.ets` file.
#[derive(Debug, Clone)]
struct CorpusFile {
    relative: PathBuf,
    text: String,
    damage: Option<Damage>,
}

/// Counts over a generated corpus, for a report line or a baseline assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorpusSummary {
    /// `.ets` files generated.
    pub files: usize,
    /// Files carrying [`Damage`].
    pub damaged: usize,
    /// Total source bytes of those files.
    pub source_bytes: usize,
}

/// A generated corpus, held in memory until [`Corpus::write`] publishes it.
#[derive(Debug, Clone)]
pub struct Corpus {
    spec: CorpusSpec,
    files: Vec<CorpusFile>,
    single_char_target: (usize, usize),
    body_only_target: (usize, usize),
}

impl Corpus {
    /// Generate the spec's files. Pure and deterministic.
    pub fn generate(spec: CorpusSpec) -> Corpus {
        let candidates = spec.edit_candidates();
        assert!(
            spec.is_valid(),
            "corpus spec must be generatable and carry two undamaged body files"
        );
        let mut files = Vec::with_capacity(spec.source_file_count());
        for module in 0..spec.modules {
            for index in 0..spec.files_per_module {
                let damage = spec.damage_at(module, index);
                files.push(CorpusFile {
                    relative: source_relative(module, index),
                    text: source_text(module, index, damage),
                    damage,
                });
            }
        }
        Corpus {
            spec,
            files,
            single_char_target: candidates[0],
            body_only_target: candidates[1],
        }
    }

    /// The file the single-character edit phase opens: the first undamaged
    /// file with a body in the corpus.
    pub const fn single_char_target(&self) -> (usize, usize) {
        self.single_char_target
    }

    /// The file the body-only edit phase opens: the second one.
    pub const fn body_only_target(&self) -> (usize, usize) {
        self.body_only_target
    }

    /// The shape this corpus was generated from.
    pub const fn spec(&self) -> CorpusSpec {
        self.spec
    }

    /// Files, damaged files, and source bytes.
    pub fn summary(&self) -> CorpusSummary {
        CorpusSummary {
            files: self.files.len(),
            damaged: self
                .files
                .iter()
                .filter(|file| file.damage.is_some())
                .count(),
            source_bytes: self.files.iter().map(|file| file.text.len()).sum(),
        }
    }

    /// Write the project below `root`: manifests first, then every source file.
    /// Creates parent directories as needed and never writes outside `root`.
    pub fn write(&self, root: &Path) -> io::Result<()> {
        let write = |relative: PathBuf, text: &str| -> io::Result<()> {
            let path = root.join(relative);
            create_parent(&path)?;
            std::fs::write(&path, text)
        };
        write(
            BUILD_PROFILE_RELATIVE.into(),
            &build_profile_text(self.spec),
        )?;
        write(APP_SCOPE_RELATIVE.into(), &app_scope_text())?;
        for module in 0..self.spec.modules {
            let module_root = PathBuf::from(module_dir_name(module));
            write(
                module_root.join("src/main/module.json5"),
                &module_manifest_text(module),
            )?;
            write(
                module_root.join("oh-package.json5"),
                &oh_package_text(module),
            )?;
        }
        for file in &self.files {
            write(file.relative.clone(), &file.text)?;
        }
        Ok(())
    }

    /// The project-relative path of one generated file.
    pub fn source_relative(&self, module: usize, index: usize) -> PathBuf {
        source_relative(module, index)
    }

    /// The absolute path of one generated file below `root`.
    pub fn source_path(&self, root: &Path, module: usize, index: usize) -> PathBuf {
        root.join(source_relative(module, index))
    }

    /// Every generated file below `root`, in generation order (module, index).
    pub fn source_files(&self, root: &Path) -> Vec<PathBuf> {
        self.files
            .iter()
            .map(|file| root.join(&file.relative))
            .collect()
    }

    /// The generated text of one file.
    pub fn text(&self, module: usize, index: usize) -> &str {
        &self.files[flat_index(self.spec, module, index)].text
    }

    /// Every generated file as `(relative path, text)` in generation order.
    pub fn entries(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.files
            .iter()
            .map(|file| (file.relative.as_path(), file.text.as_str()))
    }

    /// Whether one file is damaged.
    pub fn is_damaged(&self, module: usize, index: usize) -> bool {
        self.files[flat_index(self.spec, module, index)]
            .damage
            .is_some()
    }

    /// The project's `build-profile.json5` below `root`.
    pub fn build_profile_path(&self, root: &Path) -> PathBuf {
        root.join(BUILD_PROFILE_RELATIVE)
    }

    /// One module's `src/main/module.json5` below `root`.
    pub fn module_manifest_path(&self, root: &Path, module: usize) -> PathBuf {
        root.join(module_dir_name(module))
            .join("src/main/module.json5")
    }

    /// One module's source root below `root`.
    pub fn module_source_root(&self, root: &Path, module: usize) -> PathBuf {
        root.join(module_dir_name(module)).join("src/main/ets")
    }

    /// All module source roots below `root`.
    pub fn source_roots(&self, root: &Path) -> Vec<PathBuf> {
        (0..self.spec.modules)
            .map(|module| self.module_source_root(root, module))
            .collect()
    }
}

/// The flat index of one file in [`Corpus::files`].
fn flat_index(spec: CorpusSpec, module: usize, index: usize) -> usize {
    module * spec.files_per_module + index
}

fn create_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => std::fs::create_dir_all(parent),
        None => Ok(()),
    }
}

/// `common` for module 0, `feature<i>` otherwise.
pub fn module_dir_name(module: usize) -> String {
    if module == 0 {
        "common".to_string()
    } else {
        format!("feature{module}")
    }
}

fn unit_stem(module: usize, index: usize) -> String {
    format!("unit_{module}_{index:03}")
}

fn source_relative(module: usize, index: usize) -> PathBuf {
    PathBuf::from(module_dir_name(module))
        .join("src/main/ets")
        .join(format!("{}.ets", unit_stem(module, index)))
}

const BUILD_PROFILE_RELATIVE: &str = "build-profile.json5";
const APP_SCOPE_RELATIVE: &str = "AppScope/app.json5";

/// The `compileSdkVersion` the corpus declares. The manifest edit bumps it,
/// which moves `ParseConfig::api_level` for every source root.
pub const COMPILE_SDK_VERSION: &str = "5.0.0(12)";
/// The `compileSdkVersion` the manifest edit writes.
pub const COMPILE_SDK_VERSION_EDITED: &str = "5.0.0(13)";

fn build_profile_text(spec: CorpusSpec) -> String {
    let names: Vec<String> = (0..spec.modules).map(module_dir_name).collect();
    build_profile_text_for(&names)
}

/// The `build-profile.json5` body for a project whose modules are `names`, in
/// order. The one definition of the manifest shape: [`Corpus`] and the
/// completion-scale corpus both write exactly this.
pub(crate) fn build_profile_text_for(names: &[String]) -> String {
    let mut modules = String::new();
    for name in names {
        let _ = writeln!(
            modules,
            "    {{ \"name\": \"{name}\", \"srcPath\": \"./{name}\", \"targets\": [ {{ \"name\": \"default\", \"applyToProducts\": [ \"default\" ] }} ] }},",
        );
    }
    format!(
        "{{\n\
         \x20 \"app\": {{\n\
         \x20   \"bundleName\": \"com.example.replaybench\",\n\
         \x20   \"vendor\": \"example\",\n\
         \x20   \"versionCode\": 1000000,\n\
         \x20   \"versionName\": \"1.0.0\",\n\
         \x20   \"products\": [\n\
         \x20     {{\n\
         \x20       \"name\": \"default\",\n\
         \x20       \"signingConfig\": \"default\",\n\
         \x20       \"compileSdkVersion\": \"{COMPILE_SDK_VERSION}\",\n\
         \x20       \"compatibleSdkVersion\": \"{COMPILE_SDK_VERSION}\",\n\
         \x20       \"targetSdkVersion\": \"{COMPILE_SDK_VERSION}\",\n\
         \x20       \"runtimeOS\": \"HarmonyOS\"\n\
         \x20     }}\n\
         \x20   ]\n\
         \x20 }},\n\
         \x20 \"modules\": [\n{modules}\x20 ]\n\
         }}\n"
    )
}

/// Bump the declared `compileSdkVersion`. Changes the project's `SdkVersions`,
/// the `config_digest`, and (through `SourceRootConfig::api_level`) the
/// `ParseConfig` of every source root — while changing **no** file input.
pub fn build_profile_edit(text: &str) -> String {
    text.replace(
        &format!("\"compileSdkVersion\": \"{COMPILE_SDK_VERSION}\""),
        &format!("\"compileSdkVersion\": \"{COMPILE_SDK_VERSION_EDITED}\""),
    )
}

fn app_scope_text() -> String {
    "{\n\
     \x20 \"app\": {\n\
     \x20   \"bundleName\": \"com.example.replaybench\",\n\
     \x20   \"vendor\": \"example\",\n\
     \x20   \"versionCode\": 1000000,\n\
     \x20   \"versionName\": \"1.0.0\",\n\
     \x20   \"icon\": \"$media:app_icon\",\n\
     \x20   \"label\": \"$string:app_name\"\n\
     \x20 }\n\
     }\n"
    .to_string()
}

/// The `AppScope/app.json5` body: one definition for every corpus.
pub(crate) fn app_scope_body() -> String {
    app_scope_text()
}

fn module_manifest_text(module: usize) -> String {
    let name = module_dir_name(module);
    let kind = if module == 0 { "har" } else { "entry" };
    module_manifest_text_for(&name, kind, &format!("{}.ets", unit_stem(module, 0)))
}

/// A module's `src/main/module.json5` body. The one definition of the shape;
/// the `srcEntry` is the caller's because each corpus names its own first file.
pub(crate) fn module_manifest_text_for(name: &str, kind: &str, entry: &str) -> String {
    format!(
        "{{\n\
         \x20 \"name\": \"{name}\",\n\
         \x20 \"type\": \"{kind}\",\n\
         \x20 \"srcEntry\": \"./ets/{entry}\",\n\
         \x20 \"deviceTypes\": [ \"phone\", \"tablet\" ],\n\
         \x20 \"language\": \"ets\"\n\
         }}\n"
    )
}

/// Switch one module's declared language from `ets` to `ts`. Changes the
/// module's `SourceRootConfig` (and therefore the `ParseConfig` of its files)
/// while changing no file input.
pub fn module_manifest_edit(text: &str) -> String {
    text.replace("\"language\": \"ets\"", "\"language\": \"ts\"")
}

fn oh_package_text(module: usize) -> String {
    let name = module_dir_name(module);
    let dependencies = if module == 0 {
        "{}".to_string()
    } else {
        format!("{{ \"common\": \"file:../{}\" }}", module_dir_name(0))
    };
    oh_package_text_for(&name, &dependencies)
}

/// A module's `oh-package.json5` body. The one definition of the shape; the
/// dependency object is the caller's.
pub(crate) fn oh_package_text_for(name: &str, dependencies: &str) -> String {
    format!(
        "{{\n\
         \x20 \"name\": \"{name}\",\n\
         \x20 \"version\": \"1.0.0\",\n\
         \x20 \"description\": \"synthetic replay corpus module\",\n\
         \x20 \"main\": \"\",\n\
         \x20 \"dependencies\": {dependencies}\n\
         }}\n"
    )
}

// --------------------------------------------------------------- source text

fn source_text(module: usize, index: usize, damage: Option<Damage>) -> String {
    let stem = unit_stem(module, index);
    let part = format!("Part_{module}_{index:03}");
    let widget = format!("Widget_{module}_{index:03}");
    let store = format!("Store_{module}_{index:03}");
    let render = format!("Render_{module}_{index:03}");
    let count = format!("COUNT_{module}_{index:03}");
    let mut text = String::new();
    let _ = writeln!(
        text,
        "// {stem}.ets — synthetic replay corpus file {module}/{index}."
    );
    if index > 0 {
        let previous = format!("Widget_{module}_{:03}", index - 1);
        let _ = writeln!(
            text,
            "import {{ {previous} }} from './{}';",
            unit_stem(module, index - 1)
        );
    }
    if module > 0 && index == 0 {
        let _ = writeln!(
            text,
            "import {{ BasePart, makePart }} from '../../../../common/src/main/ets/{}';",
            unit_stem(0, 0)
        );
    }
    text.push('\n');
    let _ = writeln!(
        text,
        "export interface {part} {{\n  readonly id: number;\n  label: string;\n}}\n"
    );
    let _ = writeln!(
        text,
        "export class {widget} implements {part} {{\n\
         \x20 readonly id: number;\n\
         \x20 label: string;\n\
         \x20 private parts: {part}[] = [];\n\
         \n\
         \x20 constructor(id: number, label: string) {{\n\
         \x20   this.id = id;\n\
         \x20   this.label = label;\n\
         \x20 }}\n\
         \n\
         \x20 add(part: {part}): this {{\n\
         \x20   this.parts.push(part);\n\
         \x20   return this;\n\
         \x20 }}\n\
         \n\
         \x20 total(): number {{\n\
         \x20   let sum = {};\n\
         \x20   for (const part of this.parts) {{\n\
         \x20     sum += part.id;\n\
         \x20   }}\n\
         \x20   return sum;\n\
         \x20 }}\n\
         }}\n",
        index % 7
    );
    let _ = writeln!(
        text,
        "export function {render}<T extends {part}>(items: T[]): string {{\n\
         \x20 return items.map((item) => `${{item.id}}:${{item.label}}`).join(', ');\n\
         }}\n"
    );
    let _ = writeln!(
        text,
        "export const {count}: number = {};\n",
        (module * 3 + index) % 11
    );
    let _ = writeln!(
        text,
        "export class {store} {{\n\
         \x20 private items: {part}[] = [];\n\
         \n\
         \x20 push(item: {part}): void {{\n\
         \x20   this.items.push(item);\n\
         \x20 }}\n\
         \n\
         \x20 size(): number {{\n\
         \x20   return this.items.length;\n\
         \x20 }}\n\
         }}\n"
    );
    if index > 0 {
        let previous = format!("Widget_{module}_{:03}", index - 1);
        let _ = writeln!(
            text,
            "export function Chain_{module}_{index:03}(seed: {widget}): number {{\n\
             \x20 const previous = new {previous}({}, 'previous');\n\
             \x20 return seed.total() + previous.total();\n\
             }}\n",
            index - 1
        );
    }
    if module == 0 && index == 0 {
        text.push_str(
            "export interface BasePart {\n\
             \x20 readonly id: number;\n\
             \x20 label: string;\n\
             }\n\
             \n\
             export class SimplePart implements BasePart {\n\
             \x20 readonly id: number;\n\
             \x20 label: string;\n\
             \n\
             \x20 constructor(id: number, label: string) {\n\
             \x20   this.id = id;\n\
             \x20   this.label = label;\n\
             \x20 }\n\
             }\n\
             \n\
             export function makePart(id: number, label: string): BasePart {\n\
             \x20 return new SimplePart(id, label);\n\
             }\n",
        );
    }
    if module > 0 && index == 0 {
        let _ = writeln!(
            text,
            "const base: BasePart = makePart({module}, 'base-{module}');\n\
             export const BASE_LABEL_{module}: string = base.label;\n"
        );
    }
    if index.is_multiple_of(8) {
        let _ = writeln!(
            text,
            "@Entry\n\
             @Component\n\
             struct Page_{module}_{index:03} {{\n\
             \x20 @State count: number = 0;\n\
             \n\
             \x20 build() {{\n\
             \x20   Column() {{\n\
             \x20     Text('page {module}/{index}')\n\
             \x20     Button('add')\n\
             \x20       .onClick(() => {{\n\
             \x20         this.count += 1;\n\
             \x20       }})\n\
             \x20   }}\n\
             \x20 }}\n\
             }}\n"
        );
    }
    match damage {
        Some(Damage::UnterminatedString) => {
            let _ = writeln!(text, "const BROKEN_{module}_{index:03}: string = 'open");
        }
        Some(Damage::MissingBrace) => {
            let _ = writeln!(
                text,
                "export function Broken_{module}_{index:03}(): number {{\n  return 1;"
            );
        }
        Some(Damage::TypeMismatch) => {
            let _ = writeln!(text, "const BROKEN_{module}_{index:03}: number = 'text';");
        }
        Some(Damage::MissingImport) => {
            let _ = writeln!(
                text,
                "import {{ gone }} from './unit_9_999';\n\
                 export const BROKEN_{module}_{index:03}: number = gone;"
            );
        }
        None => {}
    }
    text
}

// ---------------------------------------------------------------- the edits

/// One byte-exact edit over a corpus file: the anchor must occur exactly once,
/// and the byte span `[offset, offset + remove)` inside it is replaced by
/// `insert`.
#[derive(Debug, Clone, Copy)]
pub struct TextEditSpec {
    anchor: &'static str,
    offset: usize,
    remove: usize,
    insert: &'static str,
}

impl TextEditSpec {
    /// The byte range the edit replaces, or `None` when the anchor does not
    /// occur exactly once in `text`.
    pub fn byte_range(&self, text: &str) -> Option<Range<usize>> {
        let start = unique_anchor(text, self.anchor)?;
        Some(start + self.offset..start + self.offset + self.remove)
    }

    /// `text` after the edit, or `None` when the anchor is not unique.
    pub fn apply(&self, text: &str) -> Option<String> {
        let range = self.byte_range(text)?;
        let mut edited = String::with_capacity(text.len() - self.remove + self.insert.len());
        edited.push_str(&text[..range.start]);
        edited.push_str(self.insert);
        edited.push_str(&text[range.end..]);
        Some(edited)
    }

    /// A short human-readable description for a report line.
    pub fn describe(&self) -> String {
        format!(
            "anchor={:?} offset={} remove={} insert={:?}",
            self.anchor, self.offset, self.remove, self.insert
        )
    }

    /// The anchor text itself.
    pub const fn anchor(&self) -> &'static str {
        self.anchor
    }

    /// The text the edit inserts.
    pub const fn insert(&self) -> &'static str {
        self.insert
    }
}

fn unique_anchor(text: &str, anchor: &str) -> Option<usize> {
    let mut found = None;
    let mut from = 0;
    while let Some(offset) = text[from..].find(anchor) {
        if found.is_some() {
            return None;
        }
        let absolute = from + offset;
        found = Some(absolute);
        from = absolute + anchor.len();
    }
    found
}

/// One character replaced in a method body: `sum += part.id;` becomes
/// `sum -= part.id;`. Exactly one character of an open document changes, and
/// the file's exported surface does not move. The target file is
/// [`Corpus::single_char_target`].
pub const SINGLE_CHAR_EDIT: TextEditSpec = TextEditSpec {
    anchor: "sum += part.id;",
    offset: 4,
    remove: 1,
    insert: "-",
};

/// A whole `return` statement replaced inside a method body: `return sum;`
/// becomes `return sum + 'x';`, which adds a body-local type diagnostic and
/// moves no declaration. The target file is [`Corpus::body_only_target`].
pub const BODY_ONLY_EDIT: TextEditSpec = TextEditSpec {
    anchor: "return sum;",
    offset: 0,
    remove: "return sum;".len(),
    insert: "return sum + 'x';",
};

/// Project a byte range of `text` to the UTF-16 LSP range for it.
pub fn lsp_range(text: &str, bytes: Range<usize>) -> Option<lsp_types::Range> {
    let index = LineIndex::new(text);
    let start = u32::try_from(bytes.start).ok()?;
    let end = u32::try_from(bytes.end).ok()?;
    Some(lsp_types::Range {
        start: index.position(text, TextPosition::from(start)),
        end: index.position(text, TextPosition::from(end)),
    })
}

// --------------------------------------------------------------- querying

/// Every file the snapshot's table knows, sorted by path, as `(id, path)`.
/// Published inputs come first by path; an open document is included.
pub fn published_files(snapshot: &AnalysisSnapshot) -> Vec<(FileId, PathBuf)> {
    snapshot
        .known_paths()
        .into_iter()
        .filter_map(|path| {
            snapshot
                .file_id_for_path(&path)
                .map(|file_id| (file_id, path))
        })
        .collect()
}

/// Run the protocol-independent diagnostics entry over every file, in
/// [`published_files`] order, and return each file's ordered result.
pub fn diagnose_all(
    snapshot: &AnalysisSnapshot,
    profile: CheckProfile,
) -> Vec<(PathBuf, Vec<Diagnostic>)> {
    published_files(snapshot)
        .into_iter()
        .map(|(file_id, path)| (path, check_diagnostics(snapshot, file_id, profile)))
        .collect()
}

/// One diagnostic as `code|severity|start..end|message`: the comparable form
/// two passes must agree on, ordering included.
pub fn diagnostic_key(diagnostic: &Diagnostic) -> String {
    format!(
        "{}|{:?}|{}..{}|{}",
        diagnostic.code.number(),
        diagnostic.severity,
        u32::from(diagnostic.range.start()),
        u32::from(diagnostic.range.end()),
        diagnostic.message
    )
}

/// Total diagnostics over a result set.
pub fn total_diagnostics(results: &[(PathBuf, Vec<Diagnostic>)]) -> usize {
    results.iter().map(|(_, found)| found.len()).sum()
}

/// Whether two result sets agree file for file, diagnostic for diagnostic,
/// **ordering included**: the file order of [`diagnose_all`] and the
/// diagnostic order inside each file both have to match.
pub fn same_results(
    left: &[(PathBuf, Vec<Diagnostic>)],
    right: &[(PathBuf, Vec<Diagnostic>)],
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((left_path, left_found), (right_path, right_found))| {
                left_path == right_path
                    && left_found.len() == right_found.len()
                    && left_found
                        .iter()
                        .zip(right_found)
                        .all(|(left, right)| diagnostic_key(left) == diagnostic_key(right))
            })
}

// ------------------------------------------------------- snapshot comparison

/// Every published file input whose revision differs between two snapshots.
///
/// This is the *precise* invalidation set of the closed-file database: editing
/// one file must move exactly its own input revision, and a manifest edit that
/// changes only parser configuration must move none.
pub fn changed_input_revisions(
    before: &AnalysisSnapshot,
    after: &AnalysisSnapshot,
) -> Vec<PathBuf> {
    let mut paths = after.known_paths();
    for path in before.known_paths() {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths.retain(|path| after.input_revision(path) != before.input_revision(path));
    paths.sort();
    paths.dedup();
    paths
}

/// Every file whose *open-document* revision differs between two snapshots, as
/// `(id, path)`. An open overlay carries its edit here; the input revision of
/// the same path stays frozen (the overlay is authoritative while it is open).
pub fn changed_file_revisions(
    before: &AnalysisSnapshot,
    after: &AnalysisSnapshot,
) -> Vec<(FileId, PathBuf)> {
    let mut ids: Vec<(FileId, PathBuf)> = published_files(after);
    for (file_id, path) in published_files(before) {
        if !ids.iter().any(|(id, _)| *id == file_id) {
            ids.push((file_id, path));
        }
    }
    ids.retain(|(file_id, _)| after.file_revision(*file_id) != before.file_revision(*file_id));
    ids.sort_by(|(_, left), (_, right)| left.cmp(right));
    ids
}

/// Every file whose `ParseConfig` differs between two snapshots, as
/// `(id, path)`.
///
/// A manifest edit that only moves a source root's parser configuration is
/// invisible to [`changed_input_revisions`] and shows up here: a query cache
/// keyed on input revisions alone would keep stale parse results.
pub fn changed_parse_configs(
    before: &AnalysisSnapshot,
    after: &AnalysisSnapshot,
) -> Vec<(FileId, PathBuf)> {
    let mut ids: Vec<(FileId, PathBuf)> = published_files(after);
    for (file_id, path) in published_files(before) {
        if !ids.iter().any(|(id, _)| *id == file_id) {
            ids.push((file_id, path));
        }
    }
    ids.retain(|(file_id, _)| after.parse_config(*file_id) != before.parse_config(*file_id));
    ids.sort_by(|(_, left), (_, right)| left.cmp(right));
    ids
}

/// Apply one corpus edit through the host's LSP change path (the same call the
/// server makes for `textDocument/didChange`), returning the byte range the
/// edit replaced.
///
/// `None` means the anchor did not occur exactly once in `text`, the byte
/// range did not project to a UTF-16 position, or the host refused the change
/// (wrong URI or version); no caller may treat that as "the edit happened".
pub fn apply_lsp_edit(
    host: &mut AnalysisHost,
    uri: &str,
    version: i32,
    text: &str,
    edit: &TextEditSpec,
) -> Option<Range<usize>> {
    let bytes = edit.byte_range(text)?;
    let range = lsp_range(text, bytes.clone())?;
    host.change(
        uri,
        version,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(range),
            range_length: None,
            text: edit.insert().to_string(),
        }],
    )
    .ok()?;
    Some(bytes)
}
