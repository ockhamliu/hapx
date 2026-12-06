//! A hermetic HarmonyOS **project + SDK** fixture, usable on disk and in
//! memory.
//!
//! # Why a shared fixture
//!
//! The SDK-navigation contract — `import { X } from '@kit.ExampleKit'` must
//! resolve into the SDK declaration, never back to the import site, and the
//! declaration file may never be `didOpen`-ed — is pinned at two levels (an
//! in-memory protocol session and the real binary over real pipes). Both need
//! the *same* project tree, SDK layout and source texts, so this module is the
//! one declaration of that tree.
//!
//! # The layout
//!
//! The project is a minimal discoverable HarmonyOS module:
//!
//! ```text
//! <project>/build-profile.json5
//! <project>/entry/src/main/module.json5
//! <project>/entry/src/main/ets/pages/Index.ets
//! ```
//!
//! and the SDK is the real installed shape, rooted at the directory that
//! **contains** `openharmony` (what `--sdk-root` names):
//!
//! ```text
//! <sdk>/openharmony/ets/api/@ohos.ability.d.ts
//! <sdk>/openharmony/ets/kits/@kit.ExampleKit.d.ts
//! ```
//!
//! `SdkModel` finds `<root>/openharmony/ets` as its declaration subroot, indexes
//! the `api` declaration and the `kits` barrel, and the barrel's forwarded
//! import (`import { ability } from '@ohos.ability'; export { ability };`) is
//! resolved through the module graph.
//!
//! # In memory and on disk
//!
//! [`SdkFixture`] is an ordered `(relative path, text)` table: project files
//! relative to the project root, SDK files relative to the SDK root. Two
//! consumers read the same table:
//!
//! * [`SdkFixture::mem_io`] publishes every entry into a [`MemLoaderIo`], so a
//!   `spawn_server_with_io` session is hermetic and every provider read is
//!   recorded (the zero-extra-reads measurement);
//! * [`SdkFixture::materialize`] writes the same entries to a temporary
//!   directory and hands back the roots a server configured with explicit
//!   project/SDK/cache roots takes;
//! * [`SdkFixture::materialize_at`] writes the same entries at roots the caller
//!   already owns, which is what a `hapx serve lsp --experimental` process test
//!   needs: hapx resolves the SDK from a registered toolchain's `sdk/default`
//!   rather than from a flag.
//!
//! A protocol session that needs *both* — a real discovered project root and a
//! recording provider — materializes the fixture and then calls
//! [`Materialized::mem_io`], which publishes the table at the materialized
//! roots. Discovery still reads the manifests from disk (it always does), while
//! every source and SDK read goes through the recording provider.
//!
//! # Several projects over one SDK
//!
//! [`materialize_project_at`](SdkFixture::materialize_project_at) and
//! [`materialize_sdk_at`](SdkFixture::materialize_sdk_at) split the two tables:
//! a shared-session test writes every project independently and the SDK once.
//! [`build_profile_with_products`] and [`module_manifest_with_devices`] write
//! the product/device manifest variants such a test selects between, so the
//! fixture text is generated rather than hand-escaped JSON5.
//!
//! # Adding to the fixture
//!
//! [`SdkFixture::sdk_file`] and [`SdkFixture::project_file`] add any file at
//! any relative path, so a later stage can add `ets/component/*.d.ts` or
//! `ets/api/global/*.d.ts` without changing this API: the two canonical
//! builders ([`SdkFixture::direct_import`], [`SdkFixture::kit_import`]) are
//! conveniences over the same table, not a fixed shape.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::base_db::MemLoaderIo;

/// The project-relative path of the page every canonical fixture opens.
pub const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
/// The SDK-relative directory that holds `@ohos.*` declarations.
pub const SDK_API_REL: &str = "openharmony/ets/api";
/// The SDK-relative directory that holds `@kit.*` barrels.
pub const SDK_KITS_REL: &str = "openharmony/ets/kits";

/// The SDK-relative path of the `@ohos.ability` declaration.
pub const ABILITY_DECLARATION_REL: &str = "openharmony/ets/api/@ohos.ability.d.ts";
/// The SDK-relative path of the canonical kit barrel.
pub const EXAMPLE_KIT_REL: &str = "openharmony/ets/kits/@kit.ExampleKit.d.ts";

/// The declaration package name of [`ABILITY_DECLARATION_REL`].
pub const ABILITY_DECLARATION_NAME: &str = "@ohos.ability";
/// The package name of [`EXAMPLE_KIT_REL`].
pub const EXAMPLE_KIT_NAME: &str = "@kit.ExampleKit";

/// The project's `build-profile.json5`: one module whose source root is
/// `entry/src/main/ets`.
pub const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
/// The module manifest: an entry module whose `srcEntry` is the page.
pub const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

/// The `@ohos.ability` declaration the SDK fixture ships.
///
/// A named `export declare const`, so both a direct named import and a barrel
/// that forwards the name resolve to the same declaration token.
pub const ABILITY_DECLARATION: &str = "export declare const ability: number;\n";
/// The canonical `@kit.*` barrel: **import-then-export**, the shape every real
/// kit uses. The barrel binds `ability` from `@ohos.ability` and forwards that
/// binding under the same exported name.
pub const EXAMPLE_KIT: &str = "import { ability } from '@ohos.ability';\nexport { ability };\n";
/// The other supported barrel shape: a direct named re-export. Used as an
/// extra fixture so both shapes the server must support are covered.
pub const REEXPORT_KIT: &str = "export { ability } from '@ohos.ability';\n";

/// A page importing `@ohos.ability` directly, with a use site for `ability`.
pub const DIRECT_PAGE: &str = "import { ability } from '@ohos.ability';\nconst total = ability;\n";
/// A page importing the `@kit.ExampleKit` barrel, with a use site for
/// `ability`. The first `ability` is the import binding token, the second is
/// the use site.
pub const KIT_PAGE: &str = "import { ability } from '@kit.ExampleKit';\nconst total = ability;\n";
/// A page importing a kit that does not exist. The local declaration and its
/// use keep a resolvable in-file anchor so a failure test can prove the session
/// keeps answering.
pub const MISSING_KIT_PAGE: &str = "import { ability } from '@kit.MissingKit';\nconst total = ability;\nconst local = 1;\nconst kept = local;\n";

/// The virtual project root an unmaterialized fixture publishes under.
const MEMORY_PROJECT_ROOT: &str = "/arkts-sdk-fixture/project";
/// The virtual SDK root an unmaterialized fixture publishes under.
const MEMORY_SDK_ROOT: &str = "/arkts-sdk-fixture/sdk";

/// An ordered table of project + SDK files, and the roots they live under.
///
/// See the module docs for the layout and the two consumers. Builders consume
/// `self` and return it, so a fixture reads as one chain.
#[derive(Debug, Clone)]
pub struct SdkFixture {
    project_root: PathBuf,
    sdk_root: PathBuf,
    project_files: Vec<(PathBuf, String)>,
    sdk_files: Vec<(PathBuf, String)>,
}

impl Default for SdkFixture {
    fn default() -> SdkFixture {
        SdkFixture::new()
    }
}

impl SdkFixture {
    /// The canonical project skeleton: `build-profile.json5` and the module
    /// manifest, with no source file and no SDK yet. Roots are virtual until
    /// [`with_roots`](Self::with_roots) names real ones.
    pub fn new() -> SdkFixture {
        SdkFixture {
            project_root: PathBuf::from(MEMORY_PROJECT_ROOT),
            sdk_root: PathBuf::from(MEMORY_SDK_ROOT),
            project_files: vec![
                (
                    PathBuf::from("build-profile.json5"),
                    BUILD_PROFILE.to_string(),
                ),
                (
                    PathBuf::from("entry/src/main/module.json5"),
                    MODULE_MANIFEST.to_string(),
                ),
            ],
            sdk_files: Vec::new(),
        }
    }

    /// The in-memory protocol fixture for a **direct** `@ohos.ability` import:
    /// no regression for the pre-kit path.
    pub fn direct_import() -> SdkFixture {
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .project_file(PAGE_REL, DIRECT_PAGE)
    }

    /// The in-memory protocol fixture for the **`@kit.ExampleKit` barrel**:
    /// the page imports the kit, the kit forwards the declaration's name.
    pub fn kit_import() -> SdkFixture {
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .kit(EXAMPLE_KIT_NAME, EXAMPLE_KIT)
            .project_file(PAGE_REL, KIT_PAGE)
    }

    /// The project root the fixture's files hang off.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The SDK root the fixture's files hang off (the directory *containing*
    /// `openharmony`).
    pub fn sdk_root(&self) -> &Path {
        &self.sdk_root
    }

    /// Point the fixture at explicit roots (e.g. a materialized tempdir) instead
    /// of the virtual ones.
    pub fn with_roots(
        mut self,
        project_root: impl Into<PathBuf>,
        sdk_root: impl Into<PathBuf>,
    ) -> SdkFixture {
        self.project_root = project_root.into();
        self.sdk_root = sdk_root.into();
        self
    }

    /// Add (or replace) a project file at `rel` under the project root.
    pub fn project_file(mut self, rel: impl AsRef<Path>, text: impl Into<String>) -> SdkFixture {
        upsert(&mut self.project_files, rel.as_ref(), text.into());
        self
    }

    /// Add (or replace) an SDK file at `rel` under the SDK root.
    pub fn sdk_file(mut self, rel: impl AsRef<Path>, text: impl Into<String>) -> SdkFixture {
        upsert(&mut self.sdk_files, rel.as_ref(), text.into());
        self
    }

    /// Add a declaration `name` (`"@ohos.ability"`) at `api/<name>.d.ts`.
    pub fn declaration(mut self, name: &str, text: impl Into<String>) -> SdkFixture {
        let rel = PathBuf::from(SDK_API_REL).join(format!("{name}.d.ts"));
        upsert(&mut self.sdk_files, &rel, text.into());
        self
    }

    /// Add a kit barrel `name` (`"@kit.ExampleKit"`) at `kits/<name>.d.ts`.
    pub fn kit(mut self, name: &str, text: impl Into<String>) -> SdkFixture {
        let rel = PathBuf::from(SDK_KITS_REL).join(format!("{name}.d.ts"));
        upsert(&mut self.sdk_files, &rel, text.into());
        self
    }

    /// The absolute path of a project-relative file.
    pub fn project_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.project_root.join(rel)
    }

    /// The absolute path of an SDK-relative file.
    pub fn sdk_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.sdk_root.join(rel)
    }

    /// Publish every entry into a fresh [`MemLoaderIo`], rooted at this
    /// fixture's current roots.
    pub fn mem_io(&self) -> Arc<MemLoaderIo> {
        publish(
            &self.project_files,
            &self.sdk_files,
            &self.project_root,
            &self.sdk_root,
        )
    }

    /// Write the same table to a temporary directory and return the roots the
    /// real server's flags take.
    pub fn materialize(self) -> std::io::Result<Materialized> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_path_buf();
        let project_root = root.join("project");
        let sdk_root = root.join("sdk");
        let cache_root = root.join("cache");
        self.materialize_at(&project_root, &sdk_root)?;
        std::fs::create_dir_all(&cache_root)?;
        Ok(Materialized {
            _temp: temp,
            root,
            project_root,
            sdk_root,
            cache_root,
            fixture: self,
        })
    }

    /// Write the same table at roots the caller owns instead of a fresh
    /// temporary tree.
    ///
    /// [`materialize`](Self::materialize) invents `<temp>/project`,
    /// `<temp>/sdk` and `<temp>/cache`, which is what a server taking explicit
    /// `--project-root`/`--sdk-root`/`--cache-root` flags needs.
    /// `hapx serve lsp --experimental` instead discovers the project from
    /// `--project-path` and the SDK from a **registered toolchain**, so a
    /// process test has to place the table inside that toolchain's `sdk/default`
    /// platform directory. The caller creates those roots and owns the
    /// temporary directory; nothing here allocates one.
    ///
    /// `sdk-pkg.json` is not part of the table unless the fixture added it with
    /// [`sdk_file`](Self::sdk_file); a toolchain registration requires it.
    pub fn materialize_at(&self, project_root: &Path, sdk_root: &Path) -> std::io::Result<()> {
        self.materialize_project_at(project_root)?;
        self.materialize_sdk_at(sdk_root)
    }

    /// Write only this fixture's **project** table below `project_root`.
    ///
    /// A shared-session test puts several projects over one SDK: each project
    /// fixture writes its own project files, then one fixture writes the SDK
    /// table once with [`materialize_sdk_at`](Self::materialize_sdk_at).
    pub fn materialize_project_at(&self, project_root: &Path) -> std::io::Result<()> {
        for (rel, text) in &self.project_files {
            write_file(&project_root.join(rel), text)?;
        }
        Ok(())
    }

    /// Write only this fixture's **SDK** table below `sdk_root`.
    ///
    /// The SDK root is the directory that contains `openharmony`; several
    /// project fixtures observe the same one.
    pub fn materialize_sdk_at(&self, sdk_root: &Path) -> std::io::Result<()> {
        for (rel, text) in &self.sdk_files {
            write_file(&sdk_root.join(rel), text)?;
        }
        Ok(())
    }
}

/// One `app.products[]` declaration a [`build_profile_with_products`] variant
/// writes.
#[derive(Debug, Clone, Default)]
pub struct ProductVariant<'a> {
    pub name: &'a str,
    /// `compileSdkVersion`, e.g. `"5.0.0(12)"`.
    pub compile_sdk: Option<&'a str>,
    /// `compatibleSdkVersion`; this is the API-level gate the compatibility
    /// diagnostic reads.
    pub compatible_sdk: Option<&'a str>,
    /// `targetSdkVersion`.
    pub target_sdk: Option<&'a str>,
    /// `bundleType` (`"app"`, `"atomicService"`).
    pub bundle_type: Option<&'a str>,
    /// `buildOption.strictMode.apiCompatibilityCheck` (`"warn"`, `"error"`).
    pub compatibility: Option<&'a str>,
    /// `runtimeOS` (`"HarmonyOS"`, `"OpenHarmony"`); an atomic-service
    /// declaration cannot be judged without it.
    pub runtime_os: Option<&'a str>,
}

impl<'a> ProductVariant<'a> {
    pub fn new(name: &'a str) -> Self {
        ProductVariant {
            name,
            ..ProductVariant::default()
        }
    }
}

/// A `build-profile.json5` with one entry module and the named products.
///
/// The values are serialized from JSON, which is valid JSON5, so a product
/// variant cannot produce a document the parser rejects for fixture-only
/// escaping reasons. `default` is the product every selection falls back to;
/// a test names the variants it needs and writes one variant per project.
pub fn build_profile_with_products(products: &[ProductVariant<'_>]) -> String {
    let products: Vec<_> = products
        .iter()
        .map(|product| {
            let mut declaration = serde_json::Map::new();
            declaration.insert("name".to_owned(), serde_json::json!(product.name));
            if let Some(value) = product.compile_sdk {
                declaration.insert("compileSdkVersion".to_owned(), serde_json::json!(value));
            }
            if let Some(value) = product.compatible_sdk {
                declaration.insert("compatibleSdkVersion".to_owned(), serde_json::json!(value));
            }
            if let Some(value) = product.target_sdk {
                declaration.insert("targetSdkVersion".to_owned(), serde_json::json!(value));
            }
            if let Some(value) = product.bundle_type {
                declaration.insert("bundleType".to_owned(), serde_json::json!(value));
            }
            if let Some(value) = product.runtime_os {
                declaration.insert("runtimeOS".to_owned(), serde_json::json!(value));
            }
            if let Some(value) = product.compatibility {
                declaration.insert(
                    "buildOption".to_owned(),
                    serde_json::json!({
                        "strictMode": { "apiCompatibilityCheck": value },
                    }),
                );
            }
            serde_json::Value::Object(declaration)
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "app": {
            "products": products,
            "buildModeSet": [{ "name": "debug" }],
        },
        "modules": [{
            "name": "entry",
            "srcPath": "./entry",
            "targets": [{ "name": "default" }],
        }],
    }))
    .expect("a fixture document serializes")
}

/// A `module.json5` naming the module and its `deviceTypes` set.
pub fn module_manifest_with_devices(name: &str, device_types: &[&str]) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "module": {
            "name": name,
            "type": "entry",
            "deviceTypes": device_types,
        }
    }))
    .expect("a fixture document serializes")
}

/// A materialized [`SdkFixture`]: the temporary directory that holds it and the
/// three roots the server configuration takes. Dropping it removes the tree.
pub struct Materialized {
    /// Keeps the temporary directory alive for the fixture's lifetime.
    pub _temp: tempfile::TempDir,
    /// The temporary directory itself: holds `project/`, `sdk/` and `cache/`.
    pub root: PathBuf,
    /// `--project-root`: the discovered HarmonyOS project.
    pub project_root: PathBuf,
    /// `--sdk-root`: the directory containing `openharmony`.
    pub sdk_root: PathBuf,
    /// `--cache-root`: an empty writable directory.
    pub cache_root: PathBuf,
    fixture: SdkFixture,
}

impl Materialized {
    /// The fixture's file table, as it was written to disk.
    pub fn fixture(&self) -> &SdkFixture {
        &self.fixture
    }

    /// The absolute path of a project-relative file.
    pub fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.project_root.join(rel)
    }

    /// The absolute path of an SDK-relative file.
    pub fn sdk_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.sdk_root.join(rel)
    }

    /// The materialized SDK root itself: the directory that contains
    /// `openharmony`, which is what `SdkModel::load` takes. Returned as the
    /// stored path, so it compares equal to the paths the recording provider
    /// published.
    pub fn sdk_root(&self) -> &Path {
        &self.sdk_root
    }

    /// The materialized project root itself.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The absolute path of the canonical page.
    pub fn page_path(&self) -> PathBuf {
        self.path(PAGE_REL)
    }

    /// The same table the fixture wrote to disk, published into a recording
    /// provider **at the materialized roots**: discovery reads the manifests
    /// from disk, while every source and SDK read is the recorded one.
    pub fn mem_io(&self) -> Arc<MemLoaderIo> {
        publish(
            &self.fixture.project_files,
            &self.fixture.sdk_files,
            &self.project_root,
            &self.sdk_root,
        )
    }
}

/// Publish the two tables at the given roots.
fn publish(
    project_files: &[(PathBuf, String)],
    sdk_files: &[(PathBuf, String)],
    project_root: &Path,
    sdk_root: &Path,
) -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    for (rel, text) in project_files {
        io.add_file(project_root.join(rel), text.clone());
    }
    for (rel, text) in sdk_files {
        io.add_file(sdk_root.join(rel), text.clone());
    }
    Arc::new(io)
}

/// Add `rel -> text`, replacing an existing entry so a builder overrides a
/// default rather than publishing two texts for one path.
fn upsert(files: &mut Vec<(PathBuf, String)>, rel: &Path, text: String) {
    if let Some(slot) = files.iter_mut().find(|(existing, _)| existing == rel) {
        slot.1 = text;
    } else {
        files.push((rel.to_path_buf(), text));
    }
}

/// Write `text` at `path`, creating every missing parent directory.
fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_lsp::base_db::LoaderIo;

    #[test]
    fn the_skeleton_discovers_and_the_canonical_fixtures_resolve_their_layouts() {
        // The skeleton carries the two manifests discovery requires.
        let skeleton = SdkFixture::new();
        assert_eq!(skeleton.project_root(), Path::new(MEMORY_PROJECT_ROOT));
        assert_eq!(
            skeleton.project_path("build-profile.json5"),
            Path::new(MEMORY_PROJECT_ROOT).join("build-profile.json5")
        );

        // The kit fixture puts each file where `SdkModel` looks for it.
        let kit = SdkFixture::kit_import();
        assert_eq!(
            kit.sdk_path(EXAMPLE_KIT_REL),
            Path::new(MEMORY_SDK_ROOT)
                .join(SDK_KITS_REL)
                .join("@kit.ExampleKit.d.ts")
        );
        assert_eq!(
            kit.sdk_path(ABILITY_DECLARATION_REL),
            Path::new(MEMORY_SDK_ROOT)
                .join(SDK_API_REL)
                .join("@ohos.ability.d.ts")
        );
    }

    #[test]
    fn a_builder_replaces_a_path_instead_of_publishing_two_texts() {
        let fixture = SdkFixture::new().project_file(PAGE_REL, "const first = 1;\n");
        let replaced = fixture
            .clone()
            .project_file(PAGE_REL, "const second = 2;\n");
        let texts: Vec<&str> = replaced
            .project_files
            .iter()
            .filter(|(rel, _)| rel == Path::new(PAGE_REL))
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(texts, vec!["const second = 2;\n"], "one path, one text");

        // An SDK builder is the same: `declaration` and a later `sdk_file` at
        // the same relative path are one entry.
        let declaration = SdkFixture::new().declaration("x", "first");
        let overridden = declaration.sdk_file(format!("{SDK_API_REL}/x.d.ts"), "second");
        let texts: Vec<&str> = overridden
            .sdk_files
            .iter()
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(texts, vec!["second"]);
    }

    #[test]
    fn memory_io_publishes_every_entry_at_the_fixture_roots() {
        let fixture = SdkFixture::kit_import();
        let io = fixture.mem_io();
        let page = fixture.project_path(PAGE_REL);
        assert_eq!(
            io.read_text(&page).expect("the page is published").as_ref(),
            KIT_PAGE
        );
        assert_eq!(
            io.read_text(&fixture.sdk_path(ABILITY_DECLARATION_REL))
                .expect("the declaration is published")
                .as_ref(),
            ABILITY_DECLARATION
        );
        assert_eq!(
            io.read_text(&fixture.sdk_path(EXAMPLE_KIT_REL))
                .expect("the barrel is published")
                .as_ref(),
            EXAMPLE_KIT
        );
    }

    #[test]
    fn project_and_sdk_tables_can_be_written_to_separate_roots() {
        let fixture = SdkFixture::new()
            .project_file(PAGE_REL, "const page = 1;\n")
            .declaration("@ohos.ability", ABILITY_DECLARATION);
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("a/project");
        let sdk = temp.path().join("shared/sdk");
        let other_project = temp.path().join("b/project");
        fixture.materialize_project_at(&project).unwrap();
        fixture.materialize_project_at(&other_project).unwrap();
        fixture.materialize_sdk_at(&sdk).unwrap();

        assert!(project.join(PAGE_REL).is_file());
        assert!(other_project.join(PAGE_REL).is_file());
        assert!(sdk.join(ABILITY_DECLARATION_REL).is_file());
        // The split writers do not invent the other half.
        assert!(!project.join(ABILITY_DECLARATION_REL).exists());
        assert!(!sdk.join(PAGE_REL).exists());
    }

    #[test]
    fn a_product_variant_carries_the_configuration_dimensions() {
        let mut app = ProductVariant::new("default");
        app.compile_sdk = Some("5.0.0(12)");
        app.compatible_sdk = Some("5.0.0(10)");
        app.bundle_type = Some("app");
        app.compatibility = Some("warn");
        app.runtime_os = Some("HarmonyOS");
        let document = build_profile_with_products(&[app]);
        let parsed: serde_json::Value = serde_json::from_str(&document).unwrap();
        let product = &parsed["app"]["products"][0];
        assert_eq!(product["name"], serde_json::json!("default"));
        assert_eq!(product["compileSdkVersion"], serde_json::json!("5.0.0(12)"));
        assert_eq!(
            product["compatibleSdkVersion"],
            serde_json::json!("5.0.0(10)")
        );
        assert_eq!(product["bundleType"], serde_json::json!("app"));
        assert_eq!(
            product["buildOption"]["strictMode"]["apiCompatibilityCheck"],
            serde_json::json!("warn")
        );
        assert_eq!(product["runtimeOS"], serde_json::json!("HarmonyOS"));
        assert_eq!(parsed["modules"][0]["name"], serde_json::json!("entry"));

        let module = module_manifest_with_devices("entry", &["phone", "watch"]);
        let parsed: serde_json::Value = serde_json::from_str(&module).unwrap();
        assert_eq!(
            parsed["module"]["deviceTypes"],
            serde_json::json!(["phone", "watch"])
        );
    }

    #[test]
    fn materialize_writes_the_same_table_to_disk() {
        let materialized = SdkFixture::kit_import()
            .materialize()
            .expect("the fixture materializes");
        let page = materialized.page_path();
        assert!(page.is_file(), "the page is on disk: {}", page.display());
        assert_eq!(
            std::fs::read_to_string(&page).expect("the page reads"),
            KIT_PAGE
        );
        let declaration = materialized.sdk_path(ABILITY_DECLARATION_REL);
        assert!(declaration.is_file());
        assert_eq!(
            std::fs::read_to_string(&declaration).expect("the declaration reads"),
            ABILITY_DECLARATION
        );
        assert!(materialized.cache_root.is_dir());

        // The materialized provider publishes the same table at the same paths,
        // which is what lets a hermetic protocol test run discovery on disk
        // while the loader reads stay recorded.
        let io = materialized.mem_io();
        assert_eq!(
            io.read_text(&page).expect("the page is published").as_ref(),
            KIT_PAGE
        );
        assert_eq!(
            io.read_text(&declaration)
                .expect("the declaration is published")
                .as_ref(),
            ABILITY_DECLARATION
        );
    }
}
