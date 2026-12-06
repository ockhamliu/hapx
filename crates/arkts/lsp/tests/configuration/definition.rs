//! A configuration **field key** jumps to the exact range that declares it in
//! the trusted Schema.
//!
//! Every expectation here is measured against the fixtures below, which this
//! file owns and hand-formats: one property per line, so the range a reviewer
//! has to believe is a line and two column numbers they can read off the
//! fixture text — never a number copied out of the analyzer. The Schema the
//! assertions describe is a shape-faithful subset of the vendor's Stage
//! manifest (the real bytes stay with the `#[ignore]`d
//! `oracle_config_schema` test), and the structural facts each test depends on
//! — a local `$ref`, a `$ref` chain, a combinator, a conditional triad, an
//! escaped pointer segment, a `not` branch, a broken pointer — are the vendor's
//! own, reproduced here so the assertions are hermetic.
//!
//! Scope note: the exhaustive generated
//! key/value/offset matrix over every verified vendor Schema, with its coverage
//! ledger and gate, is 's deliverable. What is driven here is every declared
//! key of these fixtures — 14 keys, some with more than one target, across four
//! nesting depths, three branch kinds and two pointer spellings — plus the
//! fail-closed boundaries.
//!
//! # What is *not* a definition here
//!
//! A field's Schema definition and a value's project/resource definition are
//! different answers; the free-form string values in these fixtures are
//! deliberately unresolvable, and the negative test asserts they stay that way.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{
    ConfigDialect, ConfigDocument, ConfigRole, FsSchemaReader, MemSchemaReader, RolePlan,
    SchemaDefinition, SchemaDefinitionOutcome, SchemaDialect, SchemaMirror, SchemaPresentation,
    SchemaProduct, SchemaReader, SchemaRegistry, SchemaTarget,
};
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{TextPosition, path_to_uri};
use arkts_lsp_test_support::jar::build_zip;
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::Position;
use sha2::{Digest, Sha256};

// ----------------------------------------------------------------- fixtures

const ROOT: &str = "/c/schema-def";
const MODULE: &str = "/c/schema-def/entry";
const ETS_ROOT: &str = "/c/schema-def/entry/src/main/ets";
/// The file-backed role: its Schema is a file inside the toolchain root.
const MANIFEST: &str = "/c/schema-def/entry/src/main/module.json5";
/// The archive-backed role: its Schema exists only as a JAR member.
const CODE_LINTER: &str = "/c/schema-def/code-linter.json5";
/// The virtual toolchain root the hermetic tests drive the adapter with; its
/// name is what `detect_version` derives version `1.0.0` from.
const DEVECO: &str = "/c/deveco/api-1.0-ide-1.0.0";
const MANIFEST_SCHEMA_MEMBER: &str = "schema/module.json";
const ARCHIVE_DIR: &str = "plugins/openharmony/lib";
const ARCHIVE_STEM: &str = "ohos-resource-";
const ARCHIVE_MEMBER: &str = "com/huawei/deveco/res/ohos/json/schema/defs.json";

/// The file-backed Schema. Line numbers are part of the assertions below, so
/// this text is load-bearing: reformatting it means recomputing them.
const MANIFEST_SCHEMA: &str = r##"{
  "definitions": {
    "deviceKind": { "type": "string", "enum": ["phone", "tablet"] },
    "moduleName": { "$ref": "#/definitions/leaf/0" },
    "leaf": [ { "type": "string" } ],
    "odd~name": { "type": "integer" },
    "broken": { "$ref": "#/definitions/missing" }
  },
  "properties": {
    "app": {
      "type": "object",
      "properties": {
        "bundleName": { "type": "string" },
        "icon": { "$ref": "#/definitions/deviceKind" }
      }
    },
    "module": {
      "allOf": [
        { "properties": { "name": { "$ref": "#/definitions/moduleName" } } },
        { "properties": { "name": { "type": "string" }, "description": { "type": "string" } } }
      ],
      "if": { "properties": { "mode": { "const": "release" } } },
      "then": { "properties": { "tool": { "type": "string" } } },
      "else": { "properties": { "tool": { "type": "boolean" } } },
      "not": { "properties": { "forbidden": { "type": "string" } } },
      "properties": {
        "deviceTypes": { "type": "array", "items": { "type": "string" } },
        "colorMode": { "$ref": "common.json#/definitions/colorMode" },
        "abilities": {
          "type": "array",
          "items": {
            "properties": {
              "orientation": { "type": "string" },
              "label": { "$ref": "#/definitions/odd~0name" }
            }
          }
        },
        "metadata": {
          "type": "array",
          "items": [
            { "properties": { "priority": { "type": "integer" } } },
            { "properties": { "extra": { "$ref": "#/definitions/broken" } } }
          ]
        },
        "extensionAbilities": {
          "type": "array",
          "items": {
            "properties": {
              "type": { "enum": ["page", "service"], "visible": true },
              "icon": { "$ref": "#/definitions/deviceKind" }
            }
          }
        }
      }
    }
  }
}
"##;

/// The document every key in [`DECLARED_KEYS`] is queried from.
const MANIFEST_TEXT: &str = r#"{
  "app": {
    "bundleName": "com.example.hapx",
    "icon": "phone"
  },
  "module": {
    "name": "entry",
    "description": "the entry module",
    "mode": "release",
    "tool": "hvigor",
    "colorMode": "dark",
    "deviceTypes": ["phone"],
    "abilities": [
      { "orientation": "followSensor", "label": 3 }
    ],
    "metadata": [
      { "priority": 1 },
      { "extra": "anything" }
    ],
    "extensionAbilities": [
      { "name": "SearchAbility", "type": "page", "icon": "phone" }
    ],
    "forbidden": "not a declaration",
    "unknownField": "free text"
  }
}
"#;

/// The archive-backed Schema, version 1.
const ARCHIVE_SCHEMA: &str = r##"{
  "definitions": {
    "severity": { "oneOf": [ { "type": "integer" }, { "type": "string" } ] }
  },
  "properties": {
    "files": { "type": "array", "items": { "type": "string" } },
    "rules": {
      "type": "object",
      "properties": {
        "plugin:@typescript-eslint/no-explicit-any": { "$ref": "#/definitions/severity" }
      }
    }
  }
}
"##;

/// The same Schema after a toolchain update: one member byte changes, so its
/// digest — and therefore the mirror file that names it — changes with it.
const ARCHIVE_SCHEMA_V2: &str = r##"{
  "definitions": {
    "severity": { "oneOf": [ { "type": "integer", "maximum": 3 }, { "type": "string" } ] }
  },
  "properties": {
    "files": { "type": "array", "items": { "type": "string" } },
    "rules": {
      "type": "object",
      "properties": {
        "plugin:@typescript-eslint/no-explicit-any": { "$ref": "#/definitions/severity" }
      }
    }
  }
}
"##;

/// A document for the archive-backed role. The quoted key is one JSON Pointer
/// segment (`~1`) away from the name the Schema declares, which is what the
/// pointer round-trip check has to survive.
const CODE_LINTER_TEXT: &str = r#"{
  "files": ["./entry/src/main/ets/**"],
  "rules": {
    "plugin:@typescript-eslint/no-explicit-any": "error"
  }
}
"#;

/// One expected definition target: the token the range must cover, the line of
/// [`MANIFEST_SCHEMA`] that holds it, the JSON Pointer the answer names, and
/// which kind of declaration that is.
struct Target {
    field: &'static str,
    pointer: &'static str,
    token: &'static str,
    line: usize,
    kind: &'static str,
}

/// One key of [`MANIFEST_TEXT`] and the complete, ordered list of targets the
/// Schema declares for it. An empty list is an assertion, not an absence.
struct DeclaredKey {
    needle: &'static str,
    targets: &'static [Target],
}

const DECLARED_KEYS: &[DeclaredKey] = &[
    DeclaredKey {
        needle: "\"app\"",
        targets: &[Target {
            field: "app",
            pointer: "/properties/app",
            token: "\"app\"",
            line: 9,
            kind: "property",
        }],
    },
    DeclaredKey {
        needle: "\"bundleName\"",
        targets: &[Target {
            field: "bundleName",
            pointer: "/properties/app/properties/bundleName",
            token: "\"bundleName\"",
            line: 12,
            kind: "property",
        }],
    },
    DeclaredKey {
        // A `$ref` property answers its referenced definition, not itself.
        needle: "\"icon\"",
        targets: &[Target {
            field: "icon",
            pointer: "/definitions/deviceKind",
            token: "\"deviceKind\"",
            line: 2,
            kind: "ref-target",
        }],
    },
    DeclaredKey {
        needle: "\"module\"",
        targets: &[Target {
            field: "module",
            pointer: "/properties/module",
            token: "\"module\"",
            line: 16,
            kind: "property",
        }],
    },
    DeclaredKey {
        // Two `allOf` branches declare `name`; both are named, in source order
        // (the `$ref` chain resolves to the tuple element on line 4).
        needle: "\"name\"",
        targets: &[
            Target {
                field: "name",
                pointer: "/definitions/leaf/0",
                token: "{ \"type\": \"string\" }",
                line: 4,
                kind: "ref-target",
            },
            Target {
                field: "name",
                pointer: "/properties/module/allOf/1/properties/name",
                token: "\"name\"",
                line: 19,
                kind: "property",
            },
        ],
    },
    DeclaredKey {
        needle: "\"description\"",
        targets: &[Target {
            field: "description",
            pointer: "/properties/module/allOf/1/properties/description",
            token: "\"description\"",
            line: 19,
            kind: "property",
        }],
    },
    DeclaredKey {
        // `if` constrains the same instance, so it declares the field too.
        needle: "\"mode\"",
        targets: &[Target {
            field: "mode",
            pointer: "/properties/module/if/properties/mode",
            token: "\"mode\"",
            line: 21,
            kind: "property",
        }],
    },
    DeclaredKey {
        // The conditional triad: `then` and `else` are both legal sites.
        needle: "\"tool\"",
        targets: &[
            Target {
                field: "tool",
                pointer: "/properties/module/then/properties/tool",
                token: "\"tool\"",
                line: 22,
                kind: "property",
            },
            Target {
                field: "tool",
                pointer: "/properties/module/else/properties/tool",
                token: "\"tool\"",
                line: 23,
                kind: "property",
            },
        ],
    },
    DeclaredKey {
        needle: "\"deviceTypes\"",
        targets: &[Target {
            field: "deviceTypes",
            pointer: "/properties/module/properties/deviceTypes",
            token: "\"deviceTypes\"",
            line: 26,
            kind: "property",
        }],
    },
    DeclaredKey {
        needle: "\"orientation\"",
        targets: &[Target {
            field: "orientation",
            pointer: "/properties/module/properties/abilities/items/properties/orientation",
            token: "\"orientation\"",
            line: 32,
            kind: "property",
        }],
    },
    DeclaredKey {
        // `~0` in the pointer, `~` in the name: the round-trip is the point.
        // RFC 6901 spells a member named `odd~name` as `odd~0name`, so the
        // pointer reported back is the escaped one — the same spelling the
        // `$ref` above uses — while the range still covers the raw bytes
        // `"odd~name"` that the Schema file actually holds.
        needle: "\"label\"",
        targets: &[Target {
            field: "label",
            pointer: "/definitions/odd~0name",
            token: "\"odd~name\"",
            line: 5,
            kind: "ref-target",
        }],
    },
    DeclaredKey {
        // A tuple position: the element the index selects, not `items` itself.
        needle: "\"priority\"",
        targets: &[Target {
            field: "priority",
            pointer: "/properties/module/properties/metadata/items/0/properties/priority",
            token: "\"priority\"",
            line: 40,
            kind: "property",
        }],
    },
    DeclaredKey {
        needle: "\"extensionAbilities\"",
        targets: &[Target {
            field: "extensionAbilities",
            pointer: "/properties/module/properties/extensionAbilities",
            token: "\"extensionAbilities\"",
            line: 44,
            kind: "property",
        }],
    },
    DeclaredKey {
        // The pointer the recorded `stage-extension-type-union/1` amendment
        // speaks: the loaded Schema's `enum` is widened in memory, while the
        // range reported here still measures the bytes on disk.
        needle: "\"type\"",
        targets: &[Target {
            field: "type",
            pointer: "/properties/module/properties/extensionAbilities/items/properties/type",
            token: "\"type\"",
            line: 48,
            kind: "property",
        }],
    },
];

// ------------------------------------------------------------------ helpers

fn fixture_project() -> Arc<ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "schema-definition",
    )
}

fn fixture_io(manifest: &str, linter: &str) -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(ETS_ROOT)
        .add_file(Path::new(MODULE).join("src/main/module.json5"), manifest)
        .add_file(CODE_LINTER, linter)
        .add_file(
            Path::new(ETS_ROOT).join("pages/Index.ets"),
            "export const index = 1;\n",
        );
    Arc::new(io)
}

fn manifest_plan(archive_sha: [u8; 32]) -> Vec<RolePlan> {
    vec![
        RolePlan {
            role: ConfigRole::ModuleManifest,
            product: SchemaProduct::HarmonyStage,
            dialect: SchemaDialect::Draft07,
            expected_sha256: Sha256::digest(MANIFEST_SCHEMA.as_bytes()).into(),
            target: SchemaTarget::File {
                path: MANIFEST_SCHEMA_MEMBER.to_string(),
            },
        },
        RolePlan {
            role: ConfigRole::ProjectCodeLinter,
            product: SchemaProduct::HarmonyStage,
            dialect: SchemaDialect::Draft07,
            expected_sha256: archive_sha,
            target: SchemaTarget::JarMember {
                dir: ARCHIVE_DIR.to_string(),
                stem: ARCHIVE_STEM.to_string(),
                member: ARCHIVE_MEMBER.to_string(),
            },
        },
    ]
}

fn archive_reader(bytes: &[u8]) -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join(MANIFEST_SCHEMA_MEMBER),
        MANIFEST_SCHEMA.as_bytes().to_vec(),
    );
    reader.insert(
        Path::new(DEVECO)
            .join(ARCHIVE_DIR)
            .join(format!("{ARCHIVE_STEM}1.0.0.jar")),
        build_zip(&[(ARCHIVE_MEMBER, 8, bytes)]),
    );
    reader
}

/// A hermetic host over both roles, with the archive Schema served from an
/// in-memory JAR and **no** mirror: the archive role then has no openable
/// representation, which is the state the lifecycle test changes.
fn host_without_mirror(bytes: &[u8]) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(
        fixture_project(),
        Arc::new(SdkModel::empty()),
        fixture_io(MANIFEST_TEXT, CODE_LINTER_TEXT),
    )
    .with_deveco_root(Some(PathBuf::from(DEVECO)))
    .with_schema_reader(Arc::new(archive_reader(bytes)))
    .with_schema_plan(manifest_plan(Sha256::digest(bytes).into()));
    host.preload_project();
    host
}

fn document_of(text: &str) -> ConfigDocument {
    ConfigDocument::parse(text, ConfigDialect::Json5)
}

/// The LSP position just inside a key token — where a user's caret sits when
/// they ask for the field's definition.
fn caret_on(text: &str, needle: &str) -> Position {
    let byte = usize::from(caret_in(text, needle));
    let line = u32::try_from(text[..byte].matches('\n').count()).expect("line fits u32");
    let line_begin = text[..byte].rfind('\n').map_or(0, |index| index + 1);
    Position {
        line,
        character: u32::try_from(text[line_begin..byte].encode_utf16().count()).expect("column"),
    }
}

/// The byte offset just inside a key token — the caret a user has on the field.
fn caret_in(text: &str, needle: &str) -> TextPosition {
    TextPosition::from(u32::try_from(text.find(needle).expect("needle") + 1).expect("offset"))
}

/// The byte span a token occupies on one line of a fixture text. This is the
/// independent oracle every range assertion is measured against: the line is
/// hand-picked from the fixture above, and the answer is the exact span of the
/// quoted token inside that line.
fn token_span(text: &str, token: &str, line: usize) -> (usize, usize) {
    let mut offset = 0usize;
    for (index, part) in text.split_inclusive('\n').enumerate() {
        if index == line {
            let start = part.find(token).unwrap_or_else(|| {
                panic!("`{token}` is not on line {line} of the fixture:\n{part}")
            });
            return (offset + start, offset + start + token.len());
        }
        offset += part.len();
    }
    panic!("the fixture has no line {line}")
}

/// The same span as LSP coordinates, computed here rather than by the analyzer:
/// the line is the one the table names, and a column is UTF-16 code units from
/// the start of that line, which is what LSP counts.
fn token_range(text: &str, token: &str, line: usize) -> lsp_types::Range {
    let (start, end) = token_span(text, token, line);
    let line_begin = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let column = |byte: usize| {
        u32::try_from(text[line_begin..byte].encode_utf16().count()).expect("column fits u32")
    };
    let line = u32::try_from(line).expect("line fits u32");
    lsp_types::Range {
        start: Position {
            line,
            character: column(start),
        },
        end: Position {
            line,
            character: column(end),
        },
    }
}

fn registry_of(host: &AnalysisHost) -> Arc<SchemaRegistry> {
    host.snapshot().config().registry.clone()
}

fn outcome_at(
    registry: &SchemaRegistry,
    role: ConfigRole,
    text: &str,
    needle: &str,
) -> SchemaDefinitionOutcome {
    registry.field_definitions(&document_of(text), role, caret_in(text, needle))
}

/// One definition as the tuple a reviewer can check against the fixture:
/// pointer, kind, and the exact text the reported range covers.
fn describe(found: &SchemaDefinition, schema: &str) -> (String, String, String) {
    let span = (
        usize::from(found.range.start()),
        usize::from(found.range.end()),
    );
    let text = &schema[span.0..span.1];
    (
        found.pointer.clone(),
        found.kind.name().to_string(),
        text.to_string(),
    )
}

fn digest_hex(bytes: &[u8]) -> String {
    let hex = Sha256::digest(bytes).to_vec();
    let mut out = String::with_capacity(64);
    for byte in hex {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// A reader that counts every read, so a test can prove a query performs none.
#[derive(Default)]
struct CountingReader {
    inner: MemSchemaReader,
    reads: AtomicUsize,
}

impl SchemaReader for CountingReader {
    fn read(&self, path: &Path) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read(path)
    }

    fn list_files(&self, dir: &Path) -> Result<Vec<String>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.list_files(dir)
    }
}

/// Every file under `root`, with the bytes it holds: the snapshot a test
/// compares before and after a load to prove a vendor tree was not written.
/// (Not the harness's `fingerprint`, which fingerprints a parsed GreenNode.)
fn tree_snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    walk_tree(root, &mut out);
    out
}

fn walk_tree(dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let entries = std::fs::read_dir(dir).expect("read_dir");
    for entry in entries.flatten() {
        let child = entry.path();
        if child.is_dir() {
            walk_tree(&child, out);
        } else {
            out.insert(child.clone(), std::fs::read(&child).ok());
        }
    }
}

// ------------------------------------------------------------------- tests

/// Every key the fixture Schema declares answers with its own declaration: the
/// vendor file, the JSON Pointer, and the exact bytes of the declaring token.
///
/// Drives all fourteen declared keys of [`MANIFEST_TEXT`] — including the two
/// multi-target ones — through the owning module and, for a sample, through the
/// protocol edge, where the same range must arrive as LSP coordinates.
#[test]
fn schema_definition_every_declared_key() {
    let host = host_without_mirror(ARCHIVE_SCHEMA.as_bytes());
    let registry = registry_of(&host);
    let vendor = Path::new(DEVECO).join(MANIFEST_SCHEMA_MEMBER);

    for key in DECLARED_KEYS {
        let outcome = outcome_at(
            &registry,
            ConfigRole::ModuleManifest,
            MANIFEST_TEXT,
            key.needle,
        );
        let found: Vec<(String, String, String)> = outcome
            .definitions
            .iter()
            .map(|target| describe(target, MANIFEST_SCHEMA))
            .collect();
        let expected: Vec<(String, String, String)> = key
            .targets
            .iter()
            .map(|target| {
                let (start, end) = token_span(MANIFEST_SCHEMA, target.token, target.line);
                (
                    target.pointer.to_string(),
                    target.kind.to_string(),
                    MANIFEST_SCHEMA[start..end].to_string(),
                )
            })
            .collect();
        assert_eq!(found, expected, "targets for `{}`", key.needle);
        assert!(!outcome.is_truncated(), "notes: {:?}", outcome.notes);

        for (index, target) in key.targets.iter().enumerate() {
            let definition = &outcome.definitions[index];
            assert_eq!(
                definition.name, target.field,
                "field name of `{}`",
                key.needle
            );
            assert_eq!(
                definition.file, vendor,
                "a file-backed Schema is reported in the vendor's own path"
            );
            let (start, end) = token_span(MANIFEST_SCHEMA, target.token, target.line);
            assert_eq!(
                (
                    usize::from(definition.range.start()),
                    usize::from(definition.range.end())
                ),
                (start, end),
                "range of `{}` at `{}`",
                target.pointer,
                target.line
            );
        }
    }

    // The protocol edge: the same answer, projected. Line and column are the
    // fixture's own coordinates, computed here — not the analyzer's.
    let snapshot = host.snapshot();
    let uri = path_to_uri(Path::new(MANIFEST));
    let vendor_uri: lsp_types::Uri = path_to_uri(&vendor).parse().expect("a file uri");
    for needle in ["\"icon\"", "\"deviceTypes\"", "\"tool\""] {
        let locations =
            config::config_definitions(&snapshot, &uri, caret_on(MANIFEST_TEXT, needle));
        let expected: Vec<lsp_types::Location> = DECLARED_KEYS
            .iter()
            .find(|key| key.needle == needle)
            .expect("the needle is in the table")
            .targets
            .iter()
            .map(|target| lsp_types::Location {
                uri: vendor_uri.clone(),
                range: token_range(MANIFEST_SCHEMA, target.token, target.line),
            })
            .collect();
        assert_eq!(locations, expected, "projected locations for `{needle}`");
    }

    // The answer is the *same* on a second query over one snapshot: nothing in
    // the walk depends on IO, on order or on a counter.
    let again = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"name\"",
    );
    assert_eq!(
        again.definitions,
        outcome_at(
            &registry,
            ConfigRole::ModuleManifest,
            MANIFEST_TEXT,
            "\"name\""
        )
        .definitions
    );
}

/// A property whose Schema is a local `$ref` answers at the definition it names
/// — through a chain, and through a pointer whose segment had to be escaped.
#[test]
fn schema_definition_local_ref() {
    let host = host_without_mirror(ARCHIVE_SCHEMA.as_bytes());
    let registry = registry_of(&host);

    // One hop: `icon` → `#/definitions/deviceKind`.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"icon\"",
    );
    assert_eq!(outcome.definitions.len(), 1);
    assert_eq!(outcome.definitions[0].pointer, "/definitions/deviceKind");
    assert_eq!(outcome.definitions[0].kind.name(), "ref-target");
    assert_eq!(
        outcome.definitions[0].name, "icon",
        "the answer names the field the caret is on, not the definition's key"
    );
    let (start, end) = token_span(MANIFEST_SCHEMA, "\"deviceKind\"", 2);
    assert_eq!(
        (
            usize::from(outcome.definitions[0].range.start()),
            usize::from(outcome.definitions[0].range.end())
        ),
        (start, end)
    );

    // Two hops: `name` → `moduleName` → `leaf/0`, ending on a position that has
    // no key token of its own, so it reports its own span.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"name\"",
    );
    assert_eq!(outcome.definitions[0].pointer, "/definitions/leaf/0");
    let (start, end) = token_span(MANIFEST_SCHEMA, "{ \"type\": \"string\" }", 4);
    assert_eq!(
        (
            usize::from(outcome.definitions[0].range.start()),
            usize::from(outcome.definitions[0].range.end())
        ),
        (start, end),
        "a pointer into an array element names that element's own bytes"
    );

    // An escaped segment: `$ref` says `odd~0name`, the Schema's member is named
    // `odd~name`, and the pointer handed back is the canonical RFC 6901 spelling
    // `odd~0name` — an editor can re-resolve it, which the raw name could not
    // promise, while the reported range still covers the bytes `"odd~name"`.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"label\"",
    );
    assert_eq!(outcome.definitions.len(), 1, "notes: {:?}", outcome.notes);
    assert_eq!(outcome.definitions[0].pointer, "/definitions/odd~0name");
    assert_eq!(
        outcome.definitions[0]
            .document_path
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("/"),
        "module/abilities/0/label"
    );

    // A reference that leaves the document answers nothing, and says why: an
    // external `$ref` is not a definition this Schema can show.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"colorMode\"",
    );
    assert!(outcome.definitions.is_empty());
    assert!(
        outcome
            .notes
            .iter()
            .any(|note| note.contains("not a local reference")),
        "notes: {:?}",
        outcome.notes
    );

    // A chain that ends outside the Schema answers nothing either, rather than
    // reporting the last pointer it managed to resolve.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"extra\"",
    );
    assert!(outcome.definitions.is_empty());
    assert!(
        outcome
            .notes
            .iter()
            .any(|note| note.contains("does not resolve")),
        "notes: {:?}",
        outcome.notes
    );
}

/// Several legal declaration sites come back together, in one stable order:
/// combinator branches, the conditional triad, and an array's element schema.
#[test]
fn schema_definition_branch_targets() {
    let host = host_without_mirror(ARCHIVE_SCHEMA.as_bytes());
    let registry = registry_of(&host);

    let pointers = |needle: &str| -> Vec<String> {
        outcome_at(&registry, ConfigRole::ModuleManifest, MANIFEST_TEXT, needle)
            .definitions
            .iter()
            .map(|target| target.pointer.clone())
            .collect()
    };

    // `name` in two `allOf` items — one of them a `$ref` chain.
    assert_eq!(
        pointers("\"name\""),
        vec![
            "/definitions/leaf/0".to_string(),
            "/properties/module/allOf/1/properties/name".to_string(),
        ],
        "both combinator branches declare the field, and the order is source order"
    );
    // `tool` in `then` and in `else`: neither branch is knowable at query time,
    // so both are named.
    assert_eq!(
        pointers("\"tool\""),
        vec![
            "/properties/module/then/properties/tool".to_string(),
            "/properties/module/else/properties/tool".to_string(),
        ]
    );
    // `if` is a declaration site over the same instance.
    assert_eq!(
        pointers("\"mode\""),
        vec!["/properties/module/if/properties/mode".to_string()]
    );
    // An array's element schema, reached through `items`, and a tuple element,
    // reached through its index.
    assert_eq!(
        pointers("\"orientation\""),
        vec!["/properties/module/properties/abilities/items/properties/orientation".to_string()]
    );
    assert_eq!(
        pointers("\"priority\""),
        vec!["/properties/module/properties/metadata/items/0/properties/priority".to_string()]
    );

    // Stable: the same answer ten times, and never a duplicate of one pointer.
    for _ in 0..10 {
        let outcome = outcome_at(
            &registry,
            ConfigRole::ModuleManifest,
            MANIFEST_TEXT,
            "\"name\"",
        );
        let mut seen = outcome
            .definitions
            .iter()
            .map(|target| target.pointer.clone())
            .collect::<Vec<_>>();
        let before = seen.len();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), before, "one pointer must not be reported twice");
    }
}

/// An archive-backed Schema is presented as a read-only file the editor can
/// open, published at load time below the caller's cache root — and the vendor
/// installation it came from is never written.
#[test]
fn schema_definition_archive_lifecycle() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let toolchain = workspace.path().join("api-1.0-ide-1.0.0");
    let cache = workspace.path().join("cache");
    std::fs::create_dir_all(toolchain.join(MANIFEST_SCHEMA_MEMBER).parent().unwrap())
        .expect("schema dir");
    std::fs::create_dir_all(toolchain.join(ARCHIVE_DIR)).expect("archive dir");
    std::fs::write(
        toolchain.join(MANIFEST_SCHEMA_MEMBER),
        MANIFEST_SCHEMA.as_bytes(),
    )
    .expect("vendor schema");
    std::fs::write(
        toolchain
            .join(ARCHIVE_DIR)
            .join(format!("{ARCHIVE_STEM}1.0.0.jar")),
        build_zip(&[(ARCHIVE_MEMBER, 8, ARCHIVE_SCHEMA.as_bytes())]),
    )
    .expect("vendor archive");
    let vendor_before = tree_snapshot(&toolchain);

    // Without a mirror, an archive Schema has no openable representation, so
    // its fields have no definition — while the file-backed role is untouched.
    let bare = host_without_mirror(ARCHIVE_SCHEMA.as_bytes());
    let bare_registry = registry_of(&bare);
    assert!(
        outcome_at(
            &bare_registry,
            ConfigRole::ProjectCodeLinter,
            CODE_LINTER_TEXT,
            "\"files\""
        )
        .definitions
        .is_empty(),
        "no published representation means no claimed location"
    );
    assert_eq!(
        bare_registry
            .schema_source(ConfigRole::ProjectCodeLinter)
            .expect("the archive Schema loads")
            .presentation()
            .kind_name(),
        "unpublished",
        "the reason is recorded, not swallowed"
    );
    assert!(
        !outcome_at(
            &bare_registry,
            ConfigRole::ModuleManifest,
            MANIFEST_TEXT,
            "\"app\""
        )
        .definitions
        .is_empty(),
        "a file-backed role is not degraded by an archive role's mirror"
    );

    let mirror = SchemaMirror::new(cache.join("schema-definitions"));
    let mut host = AnalysisHost::with_loader_io(
        fixture_project(),
        Arc::new(SdkModel::empty()),
        fixture_io(MANIFEST_TEXT, CODE_LINTER_TEXT),
    )
    .with_deveco_root(Some(toolchain.clone()))
    .with_schema_reader(Arc::new(FsSchemaReader))
    .with_schema_plan(manifest_plan(
        Sha256::digest(ARCHIVE_SCHEMA.as_bytes()).into(),
    ))
    .with_schema_mirror(mirror.clone());
    host.preload_project();
    let registry = registry_of(&host);

    let source = registry
        .schema_source(ConfigRole::ProjectCodeLinter)
        .expect("the archive Schema loads");
    let SchemaPresentation::ArchiveMirror {
        path,
        archive,
        member,
    } = source.presentation()
    else {
        panic!(
            "an archive-backed Schema publishes a mirror, got {:?}",
            source.presentation()
        );
    };
    assert_eq!(
        archive,
        &toolchain
            .join(ARCHIVE_DIR)
            .join(format!("{ARCHIVE_STEM}1.0.0.jar"))
    );
    assert_eq!(member.as_str(), ARCHIVE_MEMBER);
    let expected_path = mirror.dir().join(format!(
        "hapx-schema-project-code-linter-{}.json",
        &digest_hex(ARCHIVE_SCHEMA.as_bytes())[..16]
    ));
    assert_eq!(
        path, &expected_path,
        "the mirror is content-addressed below the caller's cache root"
    );
    assert!(
        !path.starts_with(&toolchain),
        "nothing is published inside a vendor install"
    );
    assert!(path.exists(), "the answer names a file the editor can open");
    assert!(
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .readonly(),
        "the mirror is read-only"
    );
    assert_eq!(
        std::fs::read(path).expect("read mirror"),
        ARCHIVE_SCHEMA.as_bytes()
    );

    // The archive role's fields resolve inside that file, and a property name
    // holding a `/` survives the pointer round-trip.
    let outcome = outcome_at(
        &registry,
        ConfigRole::ProjectCodeLinter,
        CODE_LINTER_TEXT,
        "\"files\"",
    );
    assert_eq!(outcome.definitions.len(), 1, "notes: {:?}", outcome.notes);
    assert_eq!(outcome.definitions[0].pointer, "/properties/files");
    assert_eq!(outcome.definitions[0].file, *path);
    let (start, end) = token_span(ARCHIVE_SCHEMA, "\"files\"", 5);
    assert_eq!(
        (
            usize::from(outcome.definitions[0].range.start()),
            usize::from(outcome.definitions[0].range.end())
        ),
        (start, end)
    );
    let outcome = outcome_at(
        &registry,
        ConfigRole::ProjectCodeLinter,
        CODE_LINTER_TEXT,
        "\"plugin:@typescript-eslint/no-explicit-any\"",
    );
    assert_eq!(outcome.definitions.len(), 1, "notes: {:?}", outcome.notes);
    assert_eq!(
        outcome.definitions[0].pointer, "/definitions/severity",
        "the `~1`-escaped name resolves to the definition it points at"
    );
    assert_eq!(
        (
            usize::from(outcome.definitions[0].range.start()),
            usize::from(outcome.definitions[0].range.end())
        ),
        token_span(ARCHIVE_SCHEMA, "\"severity\"", 2),
        "the range is inside the mirror file the answer names"
    );
    assert_eq!(
        &std::fs::read(path).expect("mirror")[usize::from(outcome.definitions[0].range.start())
            ..usize::from(outcome.definitions[0].range.end())],
        b"\"severity\"",
        "and the same bytes read back from disk"
    );

    // The direction the lexical guard can only state as a file name: a query
    // neither writes nor opens anything. Snapshot the whole cache root — where the
    // mirror lives — drive the queries again, and require the bytes on disk to be
    // exactly what they were. A query that reached `SchemaMirror::publish` would
    // add or replace a file here, so this equality is the write-half of the proof.
    let cache_before = tree_snapshot(&cache);
    for needle in ["\"files\"", "\"plugin:@typescript-eslint/no-explicit-any\""] {
        outcome_at(
            &registry,
            ConfigRole::ProjectCodeLinter,
            CODE_LINTER_TEXT,
            needle,
        );
    }
    outcome_at(
        &registry,
        ConfigRole::ModuleManifest,
        MANIFEST_TEXT,
        "\"app\"",
    );
    assert_eq!(
        tree_snapshot(&cache),
        cache_before,
        "the query path writes nothing under the cache root"
    );

    // And the read-half, which no grep can see: take the published mirror off disk
    // and ask the same key again. The answer must be identical, because a
    // definition range is measured on the Schema source tree the load published in
    // memory — a query that opened the file it reports could not answer at all
    // once that file is gone.
    let answered_without_the_file = "\"plugin:@typescript-eslint/no-explicit-any\"";
    let before_removal = outcome_at(
        &registry,
        ConfigRole::ProjectCodeLinter,
        CODE_LINTER_TEXT,
        answered_without_the_file,
    );
    std::fs::remove_file(path).expect("the mirror file is removable");
    assert!(
        std::fs::metadata(path).is_err(),
        "the file the answer names is gone from disk"
    );
    let after_removal = outcome_at(
        &registry,
        ConfigRole::ProjectCodeLinter,
        CODE_LINTER_TEXT,
        answered_without_the_file,
    );
    assert_eq!(
        after_removal, before_removal,
        "an archive-backed definition is answered from the published source tree, not by opening the mirror"
    );
    // Restore the bytes so the reload and shutdown phases below see the state a
    // real load leaves behind.
    std::fs::write(path, ARCHIVE_SCHEMA.as_bytes()).expect("mirror restored");

    // The vendor installation is exactly what the user installed.
    assert_eq!(
        tree_snapshot(&toolchain),
        vendor_before,
        "a load and its queries never write into the toolchain root"
    );

    // A reload with changed bytes publishes the new digest and removes the old
    // mirror of the same role, so nothing a live registry points at is missing.
    std::fs::write(
        toolchain
            .join(ARCHIVE_DIR)
            .join(format!("{ARCHIVE_STEM}1.0.0.jar")),
        build_zip(&[(ARCHIVE_MEMBER, 8, ARCHIVE_SCHEMA_V2.as_bytes())]),
    )
    .expect("updated vendor archive");
    let mut reloaded = AnalysisHost::with_loader_io(
        fixture_project(),
        Arc::new(SdkModel::empty()),
        fixture_io(MANIFEST_TEXT, CODE_LINTER_TEXT),
    )
    .with_deveco_root(Some(toolchain.clone()))
    .with_schema_reader(Arc::new(FsSchemaReader))
    .with_schema_plan(manifest_plan(
        Sha256::digest(ARCHIVE_SCHEMA_V2.as_bytes()).into(),
    ))
    .with_schema_mirror(mirror.clone());
    reloaded.preload_project();
    let reloaded_registry = registry_of(&reloaded);
    let new_path = reloaded_registry
        .schema_source(ConfigRole::ProjectCodeLinter)
        .expect("loaded")
        .presentation()
        .path()
        .expect("a mirror")
        .to_path_buf();
    assert_ne!(
        new_path, *path,
        "a changed Schema digest is a different file"
    );
    assert!(new_path.exists());
    assert!(
        !path.exists(),
        "the previous mirror of the same role is replaced, not left dangling"
    );
    assert_eq!(
        std::fs::read(&new_path).expect("read new mirror"),
        ARCHIVE_SCHEMA_V2.as_bytes()
    );
    let outcome = outcome_at(
        &reloaded_registry,
        ConfigRole::ProjectCodeLinter,
        CODE_LINTER_TEXT,
        "\"plugin:@typescript-eslint/no-explicit-any\"",
    );
    assert_eq!(outcome.definitions.len(), 1, "notes: {:?}", outcome.notes);
    assert_eq!(outcome.definitions[0].file, new_path);
    assert_eq!(
        token_span(ARCHIVE_SCHEMA_V2, "\"severity\"", 2),
        (
            usize::from(outcome.definitions[0].range.start()),
            usize::from(outcome.definitions[0].range.end())
        )
    );
    for definition in &outcome.definitions {
        assert!(definition.file.exists(), "no target outlives its bytes");
    }
    // The changed branch is visible in the file the answer points at: the range
    // is measured against the new bytes, not the ones the old mirror held.
    assert!(
        std::fs::read(&new_path)
            .expect("read new mirror")
            .windows(b"\"maximum\": 3".len())
            .any(|window| window == b"\"maximum\": 3")
    );

    // Shutdown: the mirror removes every file it owns and nothing else.
    let remaining = mirror.clear().expect("clear");
    assert_eq!(remaining, 1);
    assert!(!new_path.exists());
    assert_eq!(
        std::fs::read_dir(mirror.dir())
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "the mirror owns only its own files"
    );
    assert_eq!(
        tree_snapshot(&toolchain).keys().collect::<Vec<_>>(),
        vendor_before.keys().collect::<Vec<_>>(),
        "and the toolchain still holds only what the user installed"
    );
}

/// Nothing is fabricated: an unknown key, a value, a comment, a document that
/// did not parse, a role with no Schema — each answers empty, and no query
/// reaches the filesystem.
#[test]
fn schema_definition_unknown_negative() {
    let counting = Arc::new(CountingReader {
        inner: archive_reader(ARCHIVE_SCHEMA.as_bytes()),
        reads: AtomicUsize::new(0),
    });
    let mut host = AnalysisHost::with_loader_io(
        fixture_project(),
        Arc::new(SdkModel::empty()),
        fixture_io(MANIFEST_TEXT, CODE_LINTER_TEXT),
    )
    .with_deveco_root(Some(PathBuf::from(DEVECO)))
    .with_schema_reader(counting.clone())
    .with_schema_plan(manifest_plan(
        Sha256::digest(ARCHIVE_SCHEMA.as_bytes()).into(),
    ));
    host.preload_project();
    let reads_after_load = counting.reads.load(Ordering::SeqCst);
    assert!(
        reads_after_load > 0,
        "the fixture proves the reader is the one the load drove"
    );

    let registry = registry_of(&host);
    let empty_cases: &[(&str, &str)] = &[
        ("\"unknownField\"", "a key the Schema does not declare"),
        ("\"forbidden\"", "a key declared only inside `not`"),
        ("\"com.example.hapx\"", "a caret inside a string value"),
        ("\"free text\"", "a free-form value"),
        ("\"entry\"", "a value in a key's own slot"),
    ];
    for (needle, why) in empty_cases {
        let outcome = outcome_at(&registry, ConfigRole::ModuleManifest, MANIFEST_TEXT, needle);
        assert!(
            outcome.definitions.is_empty() && outcome.notes.is_empty(),
            "{why} must answer nothing at all, got {:?} / {:?}",
            outcome.definitions,
            outcome.notes
        );
    }

    // A caret after `:` is a value position, not a key position.
    let after_colon = {
        let byte = MANIFEST_TEXT.find("\"bundleName\":").expect("needle") + "\"bundleName\":".len();
        TextPosition::from(u32::try_from(byte).expect("offset"))
    };
    assert!(
        registry
            .field_definitions(
                &document_of(MANIFEST_TEXT),
                ConfigRole::ModuleManifest,
                after_colon
            )
            .definitions
            .is_empty()
    );

    // A role with no Schema at all, and an unknown path, answer nothing.
    for role in [ConfigRole::ProfilePayload, ConfigRole::Unknown] {
        assert!(
            outcome_at(&registry, role, MANIFEST_TEXT, "\"app\"")
                .definitions
                .is_empty(),
            "{role:?} has no Schema, so it can have no definition"
        );
    }
    let no_schema = host_without_mirror(ARCHIVE_SCHEMA.as_bytes());
    assert!(
        outcome_at(
            &registry_of(&no_schema),
            ConfigRole::ElementResource,
            MANIFEST_TEXT,
            "\"app\""
        )
        .definitions
        .is_empty()
    );

    // A document that does not parse, or that lost bytes to a budget, cannot
    // hold an honest range: the answer is empty, not a location.
    let broken = "{\n  \"module\": {\n    \"name\":";
    assert!(
        registry
            .field_definitions(
                &document_of(broken),
                ConfigRole::ModuleManifest,
                caret_in(broken, "\"name\"")
            )
            .definitions
            .is_empty()
    );
    // A key the Schema *does* declare, in a document whose path leaves the
    // Schema before reaching it, is still nothing: no ancestor's declaration is
    // inherited.
    let orphan = "{\n  \"notDeclared\": {\n    \"deviceTypes\": []\n  }\n}\n";
    assert!(
        outcome_at(
            &registry,
            ConfigRole::ModuleManifest,
            orphan,
            "\"deviceTypes\""
        )
        .definitions
        .is_empty()
    );

    // The protocol edge stays empty too, and none of this read a file.
    let snapshot = host.snapshot();
    let uri = path_to_uri(Path::new(MANIFEST));
    for needle in ["\"unknownField\"", "\"com.example.hapx\"", "\"forbidden\""] {
        assert!(
            config::config_definitions(&snapshot, &uri, caret_on(MANIFEST_TEXT, needle)).is_empty()
        );
    }
    assert_eq!(
        counting.reads.load(Ordering::SeqCst),
        reads_after_load,
        "a definition query performs no IO"
    );
}
