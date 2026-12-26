//! Shared hermetic fixture for the configuration/resource LSP tests.
//!
//! Not a test target: it is included by each `config_lsp_*.rs` /
//! `resource_lsp_*.rs` / `stdio_config_*.rs` test through
//! `#[path = "../support/configuration.rs"] mod support;`.
//!
//! The fixture drives the real [`AnalysisHost`] load path with a hermetic
//! [`MemLoaderIo`] and a [`MemSchemaReader`], so a schema registry is actually
//! loaded (hash verification included) without reading the user's DevEco
//! installation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{
    ConfigRole, MemSchemaReader, RolePlan, SchemaDialect, SchemaProduct, SchemaTarget,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp_test_support::jar;
use arkts_lsp_test_support::snapshot::single_module_project;
use sha2::{Digest, Sha256};

pub const ROOT: &str = "/c/routing";
pub const MODULE: &str = "/c/routing/entry";
pub const ETS_ROOT: &str = "/c/routing/entry/src/main/ets";
pub const RESOURCES: &str = "/c/routing/entry/src/main/resources";
pub const ELEMENT: &str = "/c/routing/entry/src/main/resources/base/element/string.json";
/// A half-written element document, so a test can complete inside it.
pub const ELEMENT_DRAFT: &str = "/c/routing/entry/src/main/resources/base/element/draft.json";
/// A qualifier variant of the same `app.string.app_name` identity.
pub const ELEMENT_DARK: &str = "/c/routing/entry/src/main/resources/dark/element/string.json";
/// A binary media resource: present in the listing with its (bounded) bytes.
pub const MEDIA: &str = "/c/routing/entry/src/main/resources/base/media/icon.png";
/// A qualified media variant of the same `app.media.icon` identity. It is not
/// in the shared fixture's loader map by default: the preview tests add it
/// with [`arkts_lsp::base_db::MemLoaderIo::add_bytes`] to keep every other
/// test's published inputs unchanged.
pub const MEDIA_DARK: &str = "/c/routing/entry/src/main/resources/dark/media/icon.png";
/// A valid 1x1 opaque black PNG, a distinct payload from [`MEDIA_BYTES`].
pub const MEDIA_DARK_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x60, 0x60, 0x60, 0xf8,
    0x0f, 0x00, 0x01, 0x04, 0x01, 0x00, 0x80, 0xbb, 0xd1, 0x5b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
/// The base media file's bytes: a valid 1x1 transparent PNG, so a preview is
/// real image data rather than an arbitrary byte string.
pub const MEDIA_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0xda, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x56, 0xc7, 0x2f, 0x0d, 0x00, 0x00, 0x00, 0x00, b'I', b'E',
    b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];
pub const BUILD_PROFILE: &str = "/c/routing/entry/build-profile.json5";
pub const DEVECO: &str = "/c/deveco/api-1.0-ide-1.0.0";
pub const PAGE: &str = "/c/routing/entry/src/main/ets/pages/Index.ets";
/// A verified profile purpose: the pages profile `module.json5` names.
pub const MAIN_PAGES: &str = "/c/routing/entry/src/main/resources/base/profile/main_pages.json";
/// The other verified profile purpose; its real-world shortcut document is a
/// top-level `allowToBackupRestore` boolean the vendor schema does not declare.
pub const BACKUP_CONFIG: &str =
    "/c/routing/entry/src/main/resources/base/profile/backup_config.json";
/// A `profile/` payload no verified source names: syntax and references only.
pub const ROUTER_MAP: &str = "/c/routing/entry/src/main/resources/base/profile/router_map.json";
/// The project-level build configuration. Its schema is a file the toolchain
/// ships beside hvigor, so this role's plan entry is `File`-backed.
pub const HVIGOR_CONFIG: &str = "/c/routing/hvigor/hvigor-config.json5";
/// The project-level lint configuration. Its schema is a **JAR member** of the
/// same version-stamped archive the element-resource role reads.
pub const CODE_LINTER: &str = "/c/routing/code-linter.json5";
/// The version [`DEVECO`]'s own path spells, and therefore the one the
/// version-stamped archive name is built from.
pub const DEVECO_VERSION: &str = "1.0.0";
/// The code-linter schema's member path inside that archive, verbatim.
pub const CODE_LINTER_MEMBER: &str =
    "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json";

pub const MAIN_PAGES_TEXT: &str = "{\n  \"src\": [\n    \"pages/Index\"\n  ]\n}\n";
pub const BACKUP_CONFIG_TEXT: &str = "{\n  \"allowToBackupRestore\": true\n}\n";
pub const ROUTER_MAP_TEXT: &str =
    "{\n  \"routerMap\": [\n    { \"name\": \"$string:app_name\" }\n  ]\n}\n";
/// A project-level hvigor configuration that satisfies the vendor schema's two
/// required keys and uses one documented `execution` option.
pub const HVIGOR_CONFIG_TEXT: &str = "{\n  \"modelVersion\": \"5.0.5\",\n  \"dependencies\": {\n    \"@ohos/hvigor-ohos-plugin\": \"5.0.5\"\n  },\n  \"execution\": {\n    \"daemon\": true\n  }\n}\n";
/// A project-level lint configuration in the vendor's own shape: a `files`
/// list, a rule severity and no `required` at the root.
pub const CODE_LINTER_TEXT: &str = "{\n  \"files\": [\n    \"./entry/src/main/ets/**\"\n  ],\n  \"rules\": {\n    \"@typescript-eslint/no-explicit-any\": \"error\"\n  }\n}\n";

/// A shape-faithful subset of the vendor pages schema: `src` required, top-level
/// names enumerated, `window` accepted. The wording is this repository's; the
/// structure is what the assertions depend on. The real bytes are checked by the
/// `#[ignore]`d `oracle_config_schema` test.
pub const MAIN_PAGES_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "additionalProperties": true,
  "required": ["src"],
  "propertyNames": {"enum": ["src", "window"]},
  "properties": {
    "src": {
      "description": "The page routes, home page first.",
      "type": "array",
      "minItems": 1,
      "uniqueItems": true,
      "items": {"type": "string"}
    },
    "window": {
      "description": "Window configuration for the pages profile.",
      "type": "object",
      "propertyNames": {"enum": ["designWidth", "autoDesignWidth"]},
      "properties": {
        "designWidth": {"type": ["integer", "string"], "minimum": 0},
        "autoDesignWidth": {"type": "boolean"}
      }
    }
  }
}"#;

/// A shape-faithful subset of the vendor backup schema. Its three structural
/// properties are the point: no `required`, no `additionalProperties`, and a
/// `pattern` that uses look-ahead (which the `regex` crate cannot compile, so it
/// is routed to the bounded ECMAScript engine in `schema/ecma_regex.rs`).
pub const BACKUP_CONFIG_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "properties": {
    "includes": {
      "description": "The directories to back up.",
      "type": "array",
      "items": {"type": "string", "pattern": "^(?!.*/vendor/)(?!.*/private/).*$"}
    }
  }
}"#;

/// A shape-faithful subset of the vendor `hvigor-config-schema.json`.
///
/// Four properties of the real bytes are reproduced because the assertions
/// depend on them, and each is a fact about the vendor file rather than a
/// choice of ours:
///
/// * it declares **no** `$schema`, so the plan's dialect is `Unspecified`;
/// * `modelVersion` and `dependencies` are its two root `required` keys;
/// * `execution` spells `propertyNames` correctly, so its six-option whitelist
///   *is* enforced;
/// * `logging` spells the same keyword **`propertyName`** (singular) — the
///   vendor's own typo — which JSON Schema does not know, so that whitelist is
///   *not* enforced. The fixture keeps the typo so the test pins the honest
///   outcome instead of a check the vendor never wrote.
pub const HVIGOR_CONFIG_SCHEMA: &str = r#"{
  "type": "object",
  "propertyNames": {
    "enum": ["modelVersion", "dependencies", "execution", "logging", "debugging", "nodeOptions", "javaOptions"]
  },
  "required": ["modelVersion", "dependencies"],
  "properties": {
    "modelVersion": {"type": "string", "description": "The hvigor model version."},
    "dependencies": {"type": "object", "additionalProperties": {"type": "string"}},
    "execution": {
      "type": "object",
      "propertyNames": {
        "enum": ["analyze", "daemon", "incremental", "parallel", "typeCheck", "optimizationStrategy"]
      },
      "properties": {
        "analyze": {"type": ["string", "boolean"], "enum": ["default", "verbose", "normal", "advanced", "ultrafine", false]},
        "daemon": {"type": "boolean"},
        "incremental": {"type": "boolean"},
        "parallel": {"type": "boolean"},
        "typeCheck": {"type": "boolean"},
        "optimizationStrategy": {"type": "string", "enum": ["memory", "performance"]}
      }
    },
    "logging": {
      "type": "object",
      "propertyName": {"enum": ["level", "mode"]},
      "properties": {
        "level": {"type": "string", "enum": ["debug", "info", "warn", "error"]},
        "mode": {"type": "string"}
      }
    }
  }
}"#;

/// A shape-faithful subset of the vendor `code_linter_schema.json`.
///
/// The two facts the assertions rest on are the vendor's: the root declares
/// neither `required` nor `additionalProperties` (so any subset of its seven
/// keys is valid), and a rule's value is a `oneOf` over the two severity
/// spellings the linter accepts — the integer `0`–`3` with `minimum`/`maximum`,
/// or `off`/`suggestion`/`warn`/`error` — plus the `[severity, options]` tuple.
/// `rules` is an open-keyed object (a dynamic rule name), and `overrides[]`
/// carries its own key whitelist and a `contains` on `files`.
///
/// The literal is `r##"…"##` because the schema's own `$ref` pointers spell the
/// `"#` sequence.
pub const CODE_LINTER_SCHEMA: &str = r##"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "propertyNames": {
    "enum": ["files", "ignore", "plugins", "ruleSet", "rules", "overrides", "extRuleSet"]
  },
  "definitions": {
    "ruleSeverity": {
      "oneOf": [
        {"type": "integer", "minimum": 0, "maximum": 3},
        {"type": "string", "enum": ["off", "suggestion", "warn", "error"]}
      ]
    },
    "rule": {
      "oneOf": [
        {"$ref": "#/definitions/ruleSeverity"},
        {
          "type": "array",
          "minItems": 1,
          "items": [
            {"$ref": "#/definitions/ruleSeverity"},
            {"oneOf": [{"type": "object"}, {"type": "string"}]}
          ]
        }
      ]
    }
  },
  "properties": {
    "files": {"type": "array", "description": "The files to lint.", "items": {"type": "string"}},
    "ignore": {"type": "array", "items": {"type": "string"}},
    "plugins": {"type": "array", "items": {"type": "string"}},
    "ruleSet": {
      "type": "array",
      "items": {"type": "string", "enum": ["plugin:@typescript-eslint/recommended", "plugin:@typescript-eslint/all"]}
    },
    "rules": {"type": "object", "additionalProperties": {"$ref": "#/definitions/rule"}},
    "overrides": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["files"],
        "propertyNames": {"enum": ["files", "excluded", "rules", "extRules"]},
        "properties": {
          "files": {"type": "array", "minItems": 1, "contains": {"type": "string"}, "items": {"type": "string"}},
          "excluded": {"type": "array", "items": {"type": "string"}},
          "rules": {"type": "object", "additionalProperties": {"$ref": "#/definitions/rule"}},
          "extRules": {"type": "object"}
        }
      }
    },
    "extRuleSet": {"type": "array", "items": {"type": "object"}}
  }
}"##;

/// The module build profile schema.
pub const MODULE_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "apiType": {"type": "string", "enum": ["fa", "stage"], "description": "The API model."},
    "modules": {"type": "array", "description": "Module descriptors."}
  }
}"#;

/// The element resource schema.
pub const ELEMENT_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "string": {
      "type": "array",
      "description": "String resources.",
      "items": {
        "type": "object",
        "required": ["name", "value"],
        "additionalProperties": false,
        "properties": {
          "name": {"type": "string"},
          "value": {"type": "string"}
        }
      }
    }
  }
}"#;

pub const ELEMENT_TEXT: &str =
    "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"App\" }\n  ]\n}\n";

pub const PAGE_TEXT: &str = "const title = $r('app.string.app_name');\n";

pub fn project() -> Arc<ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "config-lsp",
    )
}

pub fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(ETS_ROOT)
        .add_file(PAGE, PAGE_TEXT)
        .add_file(
            BUILD_PROFILE,
            "{\n  \"apiType\": \"stage\",\n  \"modules\": []\n}\n",
        )
        .add_file(ELEMENT, ELEMENT_TEXT)
        .add_file(
            ELEMENT_DARK,
            "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"Dark\" }\n  ]\n}\n",
        )
        .add_bytes(MEDIA, MEDIA_BYTES)
        .add_file(ELEMENT_DRAFT, "{ }\n")
        .add_file(MAIN_PAGES, MAIN_PAGES_TEXT)
        .add_file(BACKUP_CONFIG, BACKUP_CONFIG_TEXT)
        .add_file(ROUTER_MAP, ROUTER_MAP_TEXT);
    Arc::new(io)
}

/// [`io`] plus the two project-level configuration documents.
///
/// A separate entry point rather than two more files in [`io`]: the project
/// roles' tests are the only callers that want them, and leaving [`io`]
/// byte-identical keeps every other test's published inputs exactly as they
/// were.
pub fn io_with_project_config() -> Arc<MemLoaderIo> {
    let io = io();
    io.add_file(HVIGOR_CONFIG, HVIGOR_CONFIG_TEXT)
        .add_file(CODE_LINTER, CODE_LINTER_TEXT);
    io
}

pub fn schema_reader(module_schema: &str) -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join("schema/module.json"),
        module_schema.as_bytes().to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join("schema/element.json"),
        ELEMENT_SCHEMA.as_bytes().to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join("schema/main_pages.json"),
        MAIN_PAGES_SCHEMA.as_bytes().to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join("schema/backup_config.json"),
        BACKUP_CONFIG_SCHEMA.as_bytes().to_vec(),
    );
    reader
}

pub fn plan(module_schema: &str) -> Vec<RolePlan> {
    let file_role = |role: ConfigRole, product: SchemaProduct, path: &str, bytes: &str| RolePlan {
        role,
        product,
        dialect: SchemaDialect::Draft07,
        expected_sha256: Sha256::digest(bytes.as_bytes()).into(),
        target: SchemaTarget::File {
            path: path.to_string(),
        },
    };
    vec![
        file_role(
            ConfigRole::ModuleBuildProfile,
            SchemaProduct::Hvigor,
            "schema/module.json",
            module_schema,
        ),
        file_role(
            ConfigRole::ElementResource,
            SchemaProduct::Resource,
            "schema/element.json",
            ELEMENT_SCHEMA,
        ),
        file_role(
            ConfigRole::ProfileMainPages,
            SchemaProduct::HarmonyStage,
            "schema/main_pages.json",
            MAIN_PAGES_SCHEMA,
        ),
        file_role(
            ConfigRole::ProfileBackupConfig,
            SchemaProduct::HarmonyStage,
            "schema/backup_config.json",
            BACKUP_CONFIG_SCHEMA,
        ),
    ]
}

/// A host over the fixture project with the module schema loaded, preloaded.
pub fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    host_with_schema(io, MODULE_SCHEMA)
}

/// [`host`] with the module schema's bytes chosen by the caller (so a test can
/// move the schema identity and watch the result id move).
pub fn host_with_schema(io: Arc<MemLoaderIo>, module_schema: &str) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(schema_reader(module_schema)))
        .with_schema_plan(plan(module_schema));
    host.preload_project();
    host
}

/// The shared ZIP writer, so a test that drives the archive path builds its
/// fixture with the same code — and therefore the same format subset — as the
/// fixture's own archive below.
pub fn jar_for(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
    jar::build_zip(entries)
}

/// The DevEco root's version-stamped archive, in memory, holding the
/// code-linter schema's member — the one verified schema that exists only
/// inside a JAR, so the member path is exercised rather than simulated.
pub fn code_linter_jar() -> Vec<u8> {
    jar_for(&[(CODE_LINTER_MEMBER, 8, CODE_LINTER_SCHEMA.as_bytes())])
}

/// [`plan`] plus the two project-level roles, at the **real** adapter plan's
/// paths, dialects and product assignment: the hvigor role is a file beside
/// hvigor and declares no dialect, the code-linter role is a member of the
/// version-stamped archive and declares draft-07.
pub fn plan_with_project_config() -> Vec<RolePlan> {
    let mut plan = plan(MODULE_SCHEMA);
    plan.push(RolePlan {
        role: ConfigRole::ProjectHvigorConfig,
        product: SchemaProduct::Hvigor,
        dialect: SchemaDialect::Unspecified,
        expected_sha256: Sha256::digest(HVIGOR_CONFIG_SCHEMA.as_bytes()).into(),
        target: SchemaTarget::File {
            path: "schema/hvigor-config.json".to_string(),
        },
    });
    plan.push(RolePlan {
        role: ConfigRole::ProjectCodeLinter,
        product: SchemaProduct::HarmonyStage,
        dialect: SchemaDialect::Draft07,
        expected_sha256: Sha256::digest(CODE_LINTER_SCHEMA.as_bytes()).into(),
        target: SchemaTarget::JarMember {
            dir: "plugins/openharmony/lib".to_string(),
            stem: "ohos-resource-".to_string(),
            member: CODE_LINTER_MEMBER.to_string(),
        },
    });
    plan
}

/// [`schema_reader`] plus the two project roles' bytes, under the paths
/// [`plan_with_project_config`] names.
pub fn schema_reader_with_project_config() -> MemSchemaReader {
    let mut reader = schema_reader(MODULE_SCHEMA);
    reader.insert(
        Path::new(DEVECO).join("schema/hvigor-config.json"),
        HVIGOR_CONFIG_SCHEMA.as_bytes().to_vec(),
    );
    reader.insert(
        Path::new(DEVECO).join(format!(
            "plugins/openharmony/lib/ohos-resource-{DEVECO_VERSION}.jar"
        )),
        code_linter_jar(),
    );
    reader
}

/// A host over the fixture project with the two project-level roles loaded.
pub fn host_with_project_config(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(DEVECO)))
        .with_schema_reader(Arc::new(schema_reader_with_project_config()))
        .with_schema_plan(plan_with_project_config());
    host.preload_project();
    host
}

/// A host with **no** DevEco root: the honest no-schema state.
pub fn host_without_deveco(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
    host.preload_project();
    host
}

/// The fixture's own surface check.
///
/// Every item above is reachable from a test file, but each test file includes
/// this module separately, so the compiler sees a different subset in each and
/// would otherwise report the rest as dead code. Rather than silence that with
/// an `allow` (which this repository forbids), the fixture reads its own
/// surface once: the items become live, and a constant that stops being used by
/// any test still has to be listed here deliberately.
#[expect(
    dead_code,
    reason = "the fixture's surface check: reading each item keeps it live in every including test target, and it is never called"
)]
fn surface() {
    let _ = (
        ROOT,
        MODULE,
        ETS_ROOT,
        RESOURCES,
        ELEMENT,
        ELEMENT_DRAFT,
        ELEMENT_DARK,
        MEDIA,
        MEDIA_BYTES,
        MEDIA_DARK,
        MEDIA_DARK_BYTES,
        BUILD_PROFILE,
        DEVECO,
        PAGE,
        MAIN_PAGES,
        BACKUP_CONFIG,
        ROUTER_MAP,
        DEVECO_VERSION,
        CODE_LINTER_MEMBER,
        HVIGOR_CONFIG,
        CODE_LINTER,
        MODULE_SCHEMA,
        ELEMENT_SCHEMA,
        MAIN_PAGES_SCHEMA,
        BACKUP_CONFIG_SCHEMA,
        HVIGOR_CONFIG_SCHEMA,
        CODE_LINTER_SCHEMA,
        ELEMENT_TEXT,
        PAGE_TEXT,
        MAIN_PAGES_TEXT,
        BACKUP_CONFIG_TEXT,
        ROUTER_MAP_TEXT,
        HVIGOR_CONFIG_TEXT,
        CODE_LINTER_TEXT,
        project as fn() -> Arc<ProjectModel>,
        io as fn() -> Arc<MemLoaderIo>,
        io_with_project_config as fn() -> Arc<MemLoaderIo>,
        jar_for as fn(&[(&str, u16, &[u8])]) -> Vec<u8>,
        code_linter_jar as fn() -> Vec<u8>,
        plan_with_project_config as fn() -> Vec<RolePlan>,
        schema_reader_with_project_config as fn() -> MemSchemaReader,
        host as fn(Arc<MemLoaderIo>) -> AnalysisHost,
        host_with_schema as fn(Arc<MemLoaderIo>, &str) -> AnalysisHost,
        host_with_project_config as fn(Arc<MemLoaderIo>) -> AnalysisHost,
        host_without_deveco as fn(Arc<MemLoaderIo>) -> AnalysisHost,
    );
}
