//! The fixed corpus of the `check_watch_bench` observation.
//!
//! One hermetic HarmonyOS project and one **synthetic SDK**, shared by the
//! committed example and the hermetic tests that pin its shape. The SDK is not
//! an empty directory: it carries a versioned `sdk-pkg.json`, one package
//! declaration the edited module imports, and ambient component/global
//! declarations. A cold round therefore scans an SDK and parses declaration
//! files, and an incremental round must show that it did neither again.
//!
//! The tree is deliberately the two-level shape an installed SDK has
//! (`<root>/default/openharmony/ets`), not a flat test directory, so the scan
//! walks the same discovery ladder production does. Everything is generated in
//! a temporary directory; nothing is read from a real DevEco installation.

use std::fs;
use std::path::PathBuf;

/// Targets the corpus enumerates: [`Index`](CheckWatchCorpus::index),
/// [`Consumer`](CheckWatchCorpus::consumer) and the 200 independent pages.
pub const TARGETS: usize = 202;

/// The SDK's `compileSdkLevel`, read from `sdk-pkg.json`'s `data.apiVersion`.
pub const SDK_API_VERSION: u32 = 26;

/// The edited module, with the SDK package imported so the warm rounds keep
/// resolving it, and with nothing diagnostic.
pub const CLEAN_BODY: &str = "import { fixtureName } from '@ohos.fixture';\n\
export const value: number = 1;\n\
export const sdkName: string = fixtureName();\n\
export const globalValue: number = fixtureGlobal;\n";

/// [`CLEAN_BODY`] plus one syntax error, the ordinary-edit cell's other phase.
pub const BROKEN_BODY: &str = "import { fixtureName } from '@ohos.fixture';\n\
export const value: number = 1;\n\
export const sdkName: string = fixtureName();\n\
export const broken = ;\n";

/// The declaration of the imported package. Its content changes are the
/// environment changes the rebuild cell exercises.
pub const SDK_DECLARATION: &str = "export interface FixtureSdk {\n  readonly name: string;\n}\n\
export declare function fixtureName(): string;\n";

/// A project plus SDK on disk. Dropping the value removes the tree.
pub struct CheckWatchCorpus {
    directory: tempfile::TempDir,
}

impl Default for CheckWatchCorpus {
    fn default() -> Self {
        Self::new()
    }
}

impl CheckWatchCorpus {
    /// Build the whole tree: project manifests, 202 targets and the SDK.
    pub fn new() -> Self {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let root = directory.path();
        fs::create_dir_all(root.join("entry/src/main/ets/pages")).expect("create the source root");
        fs::create_dir_all(root.join("entry/src/main/resources/base/element"))
            .expect("create the resource root");
        fs::write(root.join("oh-package.json5"), "{ name: 'fixture' }\n")
            .expect("write the package");
        fs::write(
            root.join("build-profile.json5"),
            r#"{
                app: {
                    products: [{ name: 'default' }],
                    buildModeSet: [{ name: 'debug' }],
                },
                modules: [{ name: 'entry', srcPath: './entry' }],
            }"#,
        )
        .expect("write the build profile");
        fs::write(root.join("entry/oh-package.json5"), "{ name: 'entry' }\n")
            .expect("write the module package");
        fs::write(
            root.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry' } }\n",
        )
        .expect("write the module");
        fs::write(
            root.join("entry/src/main/resources/base/element/string.json"),
            "{ string: [{ name: 'app_name', value: 'fixture' }] }\n",
        )
        .expect("write the resource");
        let corpus = CheckWatchCorpus { directory };
        let pages = corpus.pages();
        fs::write(pages.join("Index.ets"), CLEAN_BODY).expect("write the edited target");
        fs::write(
            pages.join("Consumer.ets"),
            "import { value } from './Index';\nexport const used: number = value;\n",
        )
        .expect("write the importing target");
        for index in 0..200 {
            fs::write(
                pages.join(format!("Page{index}.ets")),
                format!("export const page{index}: number = {index};\n"),
            )
            .expect("write an independent target");
        }
        corpus.write_sdk();
        corpus
    }

    /// The canonical project root, the identity every path below it uses.
    pub fn root(&self) -> PathBuf {
        self.directory
            .path()
            .canonicalize()
            .expect("the fixture exists")
    }

    /// The directory passed to the checker as `--sdk-root`.
    pub fn sdk_root(&self) -> PathBuf {
        self.root().join("sdk")
    }

    /// The selected platform directory (`<sdk-root>/default`).
    pub fn sdk_platform(&self) -> PathBuf {
        self.sdk_root().join("default")
    }

    /// The declaration root the scan indexes (`default/openharmony/ets`).
    pub fn sdk_declaration_root(&self) -> PathBuf {
        self.sdk_platform().join("openharmony/ets")
    }

    /// The versioned SDK metadata file the identity hashes.
    pub fn sdk_package_file(&self) -> PathBuf {
        self.sdk_platform().join("sdk-pkg.json")
    }

    /// The package declaration `Index.ets` imports.
    pub fn sdk_declaration_file(&self) -> PathBuf {
        self.sdk_declaration_root().join("api/@ohos.fixture.d.ts")
    }

    /// The ambient component declaration the SDK scan parses.
    pub fn ambient_component_file(&self) -> PathBuf {
        self.sdk_declaration_root().join("component/Fixture.d.ts")
    }

    /// The ambient global declaration the SDK scan parses.
    pub fn ambient_global_file(&self) -> PathBuf {
        self.sdk_declaration_root()
            .join("api/global/fixture-global.d.ts")
    }

    /// The edited module: every other target either is this module's consumer
    /// or reads nothing.
    pub fn index(&self) -> PathBuf {
        self.pages().join("Index.ets")
    }

    /// The target that imports [`index`](Self::index).
    pub fn consumer(&self) -> PathBuf {
        self.pages().join("Consumer.ets")
    }

    /// How many targets the initial enumeration proves.
    pub fn targets(&self) -> usize {
        TARGETS
    }

    /// Rewrite the edited module with `text`.
    pub fn write_index(&self, text: &str) {
        fs::write(self.index(), text).expect("write the edited target");
    }

    /// Rewrite the imported package declaration; its bytes are the SDK content
    /// generation, so a different `text` is a different environment.
    pub fn write_sdk_declaration(&self, text: &str) {
        fs::write(self.sdk_declaration_file(), text).expect("write the SDK declaration");
    }

    /// Rewrite the ambient component declaration: a second SDK content input,
    /// whose parsed names the scan reports.
    pub fn write_ambient_component(&self, text: &str) {
        fs::write(self.ambient_component_file(), text).expect("write the ambient declaration");
    }

    fn pages(&self) -> PathBuf {
        self.root().join("entry/src/main/ets/pages")
    }

    fn write_sdk(&self) {
        let declaration = self.sdk_declaration_file();
        fs::create_dir_all(declaration.parent().expect("a declaration directory"))
            .expect("create the declaration root");
        fs::write(&declaration, SDK_DECLARATION).expect("write the SDK declaration");
        let ambient = self.ambient_component_file();
        fs::create_dir_all(ambient.parent().expect("an ambient directory"))
            .expect("create the ambient component root");
        fs::write(
            &ambient,
            "declare interface FixtureComponent {\n  value: number;\n}\n",
        )
        .expect("write the ambient component declaration");
        let global = self.ambient_global_file();
        fs::create_dir_all(global.parent().expect("a global directory"))
            .expect("create the ambient global root");
        fs::write(&global, "declare const fixtureGlobal: number;\n")
            .expect("write the ambient global declaration");
        fs::write(
            self.sdk_package_file(),
            format!(
                r#"{{"meta":{{"version":"1.0.0"}},"data":{{"apiVersion":"{SDK_API_VERSION}","platformVersion":"26.0.0"}}}}"#
            ),
        )
        .expect("write the SDK metadata");
    }
}
