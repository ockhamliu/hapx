//! Production facts and the protocol-free projection of an overlay verdict.
//!
//! # What this module owns
//!
//! * **Configuration facts** — one bounded flattening of the project-level
//!   configuration documents a load published (and the editor overlay, when the
//!   caller reads through a snapshot). A fact is evidence: a document that was
//!   never published contributes nothing, and a field the flattening did not
//!   enumerate is `Unknown`, never `Absent`.
//! * **SDK facts** — the vendor matrix rows a load publishes, each with the
//!   exact bytes and method it was read from. Matrix values are parsed from the
//!   vendor validator at load time and are never copied into this repository;
//!   the component and API level are read from the **current** build-profile
//!   facts per query (falling back to the load's project model), so an unsaved
//!   edit wins.
//! * **Findings** — the role-scoped result of evaluating `relation` and `sdk`
//!   declarations against those facts, with the source range the protocol
//!   layer anchors a diagnostic or hover on.
//!
//! Nothing here knows about LSP types. `features/config.rs` projects a
//! [`OverlayFinding`] into a diagnostic, hover, completion or definition; the
//! evaluation itself is this module's.
//!
//! # Why the configuration facts are rebuilt per query
//!
//! The editor overlay is authoritative for a configuration document's text.
//! Freezing these facts at load time would make an unsaved `modelVersion` edit
//! invisible to the equality rule while the document itself shows the new text;
//! reading the published/overlay texts per query is IO-free and keeps one
//! answer. The matrix rows are different: they describe the installation and are
//! read once at load; the query composes them with the current window facts.

use std::path::{Path, PathBuf};

use crate::base_db::Inputs;
use crate::config_lang::model::ConfigRole;
use crate::config_lang::schema::{
    COLLECTION_RULES, CollectionRuleDescriptor, CollectionSpec, SchemaReader, detect_version,
    evaluate_collections,
    overlay::{
        COMPATIBLE_MINIMUM_ROW, ConfigFacts, DEVICE_CLASS_CONTEXT, FA_STAGE_MINIMUM_ROW, FactValue,
        FieldRef, FrozenSdkFacts, LITE_DEVICE_TYPES_ROW, MODEL_VERSION_WINDOW_CONTEXT,
        OVERLAY_VOCABULARY, RELATION_RULES, RICH_DEVICE_TYPES_ROW, RelationLimits, RelationOutcome,
        RelationRuleDescriptor, RelationSpec, ResourceKind, RuleOutcome, SDK_RULES,
        SUPPORTED_COMPILE_SDK_ROW, SdkAllowedSource, SdkApiLevel, SdkComponent, SdkContextFacts,
        SdkFactProvenance, SdkFactSet, SdkFactSource, SdkMinimumTable, SdkOutcome,
        SdkRuleDescriptor, SdkThresholdTable, SemanticFamily, Version, VersionWindow,
    },
    sha256_hex,
};
use crate::config_lang::syntax::{ConfigDocument, Cst};
use crate::project::model::ProjectModel;
use crate::text::TextRange;
use sha2::Digest as _;
use text_size::TextSize;

/// The project `hvigor/hvigor-config.json5` context.
pub const HVIGOR_CONFIG_CONTEXT: &str = "hvigor-config";
/// The project `oh-package.json5` context.
pub const OH_PACKAGE_CONTEXT: &str = "oh-package";
/// The project `build-profile.json5` context.
pub const BUILD_PROFILE_CONTEXT: &str = "build-profile";
/// The `AppScope/app.json5` context.
pub const APP_CONTEXT: &str = "app";
/// Canonical build-profile field paths a rule reads.
pub(crate) const COMPILE_SDK_PATH: &[&str] = &["compileSdkVersion"];
pub(crate) const COMPATIBLE_SDK_PATH: &[&str] = &["compatibleSdkVersion"];
pub(crate) const RUNTIME_OS_PATH: &[&str] = &["runtimeOS"];
/// A module manifest's context. Each request merges the queried manifest under
/// this one key; sibling modules are not enumerated, so a rule reads the
/// document it is projected on rather than a project-wide merge.
pub const MODULE_CONTEXT: &str = "module";

/// The most fields one document may contribute to the facts.
const MAX_FACT_FIELDS: usize = 512;
/// The deepest object/array nesting the flattening follows.
const MAX_FACT_DEPTH: usize = 12;
/// The most bytes of one configuration document the flattening reads.
const MAX_DOCUMENT_BYTES: usize = 1 << 20;
/// The relative path of the vendor validator the SDK matrix is read from.
pub const VENDOR_VALIDATE_UTIL: &str =
    "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js";
/// The vendor method that owns the minimum-compatible matrix.
pub const VENDOR_MATRIX_METHOD: &str = "ValidateUtil.hosApiCompatible";
/// The vendor file that publishes the model and SDK version constants.
pub const VENDOR_VERSION_CONST: &str = "tools/hvigor/hvigor-ohos-plugin/src/const/version-const.js";
/// The installed SDK's own identity file: `data.platformVersion` is the
/// supported compile/model version of this toolchain.
pub const SDK_PACKAGE_JSON: &str = "sdk/default/sdk-pkg.json";
/// The vendor method that owns the FA/Stage conditional minimum.
pub const VENDOR_API_COMPATIBLE_METHOD: &str = "ValidateUtil.apiCompatibleCheck";
/// The vendor file/method that owns the compatible-SDK minimum constants.
pub const VENDOR_VERSION_CONST_METHOD: &str = "VersionConst.minimum-compatible";
/// The row name the production rule declares for that matrix.
pub const HOS_API_COMPATIBILITY_ROW: &str = "hos.api-compatibility";
/// The module build-profile context the FA/Stage branch comes from.
pub const MODULE_BUILD_PROFILE_CONTEXT: &str = "module-build-profile";
/// The `form_config.json` context a form-config document publishes.
///
/// The vendor's `isDefaultCheck`/`checkUpdateEnable` run on the form
/// collection, so the document is merged under its own context instead of being
/// read as a module manifest.
pub const FORM_CONFIG_CONTEXT: &str = "form-config";

/// One project configuration text, as the fact builder sees it.
#[derive(Debug, Clone, Copy)]
pub struct ConfigFactDocument<'a> {
    pub context: &'static str,
    pub text: &'a str,
}

/// Flatten `documents` into one frozen fact set.
///
/// A document that cannot be parsed contributes nothing: a half-written
/// configuration file is not evidence about fields it does not contain, so the
/// affected rules answer `Unknown` rather than `Absent`.
pub fn config_facts<'a>(
    documents: impl IntoIterator<Item = ConfigFactDocument<'a>>,
) -> ConfigFacts {
    let mut facts = ConfigFacts::new();
    for document in documents {
        if document.text.len() > MAX_DOCUMENT_BYTES {
            continue;
        }
        let Ok(value) = json5::from_str::<serde_json::Value>(document.text) else {
            continue;
        };
        let mut inserted = 0;
        flatten(
            &value,
            document.context,
            &mut Vec::new(),
            0,
            &mut inserted,
            &mut facts,
        );
    }
    facts
}

fn insert_fact(
    context: &'static str,
    path: &[String],
    value: FactValue,
    inserted: &mut usize,
    facts: &mut ConfigFacts,
) {
    let segments: Vec<&str> = path.iter().map(String::as_str).collect();
    facts.insert(context, &segments, value);
    *inserted += 1;
}

/// Merge one more document into `facts` under `context`. The current
/// document's text wins over a project-wide published copy of the same path,
/// because that is what makes the editor overlay authoritative.
pub fn merge_document(facts: &mut ConfigFacts, context: &'static str, text: &str) {
    if text.len() > MAX_DOCUMENT_BYTES {
        return;
    }
    let Ok(value) = json5::from_str::<serde_json::Value>(text) else {
        return;
    };
    let mut inserted = 0;
    flatten(&value, context, &mut Vec::new(), 0, &mut inserted, facts);
}

fn flatten(
    value: &serde_json::Value,
    context: &'static str,
    path: &mut Vec<String>,
    depth: usize,
    inserted: &mut usize,
    facts: &mut ConfigFacts,
) {
    if depth > MAX_FACT_DEPTH || *inserted >= MAX_FACT_FIELDS {
        return;
    }
    match value {
        serde_json::Value::Null => {
            insert_fact(context, path, FactValue::Absent, inserted, facts);
        }
        serde_json::Value::Bool(value) => {
            insert_fact(
                context,
                path,
                FactValue::Text(value.to_string()),
                inserted,
                facts,
            );
        }
        serde_json::Value::Number(value) => {
            insert_fact(
                context,
                path,
                FactValue::Text(value.to_string()),
                inserted,
                facts,
            );
        }
        serde_json::Value::String(value) => {
            insert_fact(
                context,
                path,
                FactValue::Text(value.clone()),
                inserted,
                facts,
            );
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                insert_fact(context, path, FactValue::Empty, inserted, facts);
                return;
            }
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                flatten(item, context, path, depth + 1, inserted, facts);
                path.pop();
            }
        }
        serde_json::Value::Object(fields) => {
            if fields.is_empty() {
                insert_fact(context, path, FactValue::Empty, inserted, facts);
                return;
            }
            for (key, item) in fields {
                path.push(key.clone());
                flatten(item, context, path, depth + 1, inserted, facts);
                path.pop();
            }
        }
    }
}

/// The configuration facts a snapshot publishes for the project-level roles.
///
/// `None` means the document is not published by this load: the builder records
/// no context for it, and the rules that read it answer `Unknown`. It never
/// substitutes an empty context, because "a load did not publish this file" and
/// "the file is empty" are different facts.
pub fn project_config_facts(snapshot: &crate::analysis::snapshot::AnalysisSnapshot) -> ConfigFacts {
    let root = &snapshot.project.root;
    let mut facts = ConfigFacts::new();
    for (context, path) in [
        (
            HVIGOR_CONFIG_CONTEXT,
            root.join("hvigor/hvigor-config.json5"),
        ),
        (OH_PACKAGE_CONTEXT, root.join("oh-package.json5")),
        (BUILD_PROFILE_CONTEXT, root.join("build-profile.json5")),
        (APP_CONTEXT, root.join("AppScope/app.json5")),
    ] {
        let Some(text) = snapshot.text_for_path(&path) else {
            continue;
        };
        if text.len() > MAX_DOCUMENT_BYTES {
            continue;
        }
        let Ok(value) = json5::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let mut inserted = 0;
        flatten(
            &value,
            context,
            &mut Vec::new(),
            0,
            &mut inserted,
            &mut facts,
        );
    }
    // Canonical fields are filled only when the document does not declare them
    // itself. The document's own value (top-level, or the first occurrence
    // under `app.products[]`) always wins, so an unsaved build-profile edit is
    // what the rule sees; the load-time project model is the fallback for a
    // field the published text never spelled.
    fill_canonical(
        &mut facts,
        COMPILE_SDK_PATH,
        snapshot.project.sdk.compile.as_deref(),
    );
    fill_canonical(
        &mut facts,
        COMPATIBLE_SDK_PATH,
        snapshot.project.sdk.compatible.as_deref(),
    );
    fill_canonical(&mut facts, RUNTIME_OS_PATH, None);
    fill_api_type(&mut facts, snapshot);
    fill_atomic_service(&mut facts);
    // The supported-window fact is a toolchain fact the load froze with its
    // citation; it is republished into every query's facts so an unsaved
    // `modelVersion` edit is judged against the same installed window.
    if let Some(window) = snapshot.config().model_version_window.as_ref() {
        facts.insert(
            MODEL_VERSION_WINDOW_CONTEXT,
            &["supportedModelVersion"],
            FactValue::Text(window.text()),
        );
        facts.add_provenance(
            MODEL_VERSION_WINDOW_CONTEXT,
            &["supportedModelVersion"],
            window.minimum_provenance.clone(),
        );
        facts.add_provenance(
            MODEL_VERSION_WINDOW_CONTEXT,
            &["supportedModelVersion"],
            window.current_provenance.clone(),
        );
    }
    facts
}

/// Publish the project's FA/Stage branch as one canonical fact.
///
/// The vendor reads `apiType` from each module build profile and defaults an
/// absent field to `stageMode`; a project with modules that disagree has no one
/// branch, so the fact is explicitly unknown rather than the first module's.
/// No published module build profile means the fact is absent, not staged.
fn fill_api_type(facts: &mut ConfigFacts, snapshot: &crate::analysis::snapshot::AnalysisSnapshot) {
    let mut values: Vec<String> = Vec::new();
    let mut published = false;
    for module in &snapshot.project.modules {
        let path = module.root.join("build-profile.json5");
        let Some(text) = snapshot.text_for_path(&path) else {
            facts.insert(
                MODULE_BUILD_PROFILE_CONTEXT,
                &["apiType"],
                FactValue::Unknown("a module build profile was not published by this load"),
            );
            return;
        };
        published = true;
        if text.len() > MAX_DOCUMENT_BYTES {
            facts.insert(
                MODULE_BUILD_PROFILE_CONTEXT,
                &["apiType"],
                FactValue::Unknown("a module build profile is over the fact budget"),
            );
            return;
        }
        let Ok(value) = json5::from_str::<serde_json::Value>(&text) else {
            facts.insert(
                MODULE_BUILD_PROFILE_CONTEXT,
                &["apiType"],
                FactValue::Unknown("a module build profile could not be parsed"),
            );
            return;
        };
        match value.get("apiType") {
            // The vendor's `getApiType()` returns STAGE when the field is absent.
            None => values.push("stageMode".to_string()),
            Some(serde_json::Value::String(value)) if value == "faMode" || value == "stageMode" => {
                values.push(value.clone());
            }
            Some(_) => {
                facts.insert(
                    MODULE_BUILD_PROFILE_CONTEXT,
                    &["apiType"],
                    FactValue::Unknown("a module build profile declares an invalid apiType"),
                );
                return;
            }
        }
    }
    if !published {
        return;
    }
    let Some(first) = values.first() else {
        return;
    };
    if values.iter().any(|value| value != first) {
        facts.insert(
            MODULE_BUILD_PROFILE_CONTEXT,
            &["apiType"],
            FactValue::Unknown("modules declare different apiType branches"),
        );
        return;
    }
    facts.insert(
        MODULE_BUILD_PROFILE_CONTEXT,
        &["apiType"],
        FactValue::Text(first.clone()),
    );
}

/// Publish whether the configured product is an atomic service.
///
/// Vendor precedence: the **target** product's `bundleType`, then the project
/// manifest's `app.bundleType`, then the default `app`. `findTargetProduct`
/// selects the `default` product when no CLI product is set; another product's
/// bundle type must not answer for it. A project with products but no `default`
/// product has no target for this rule, and an invalid value is unknown.
fn fill_atomic_service(facts: &mut ConfigFacts) {
    let mut target: Option<String> = None;
    let mut products = 0usize;
    for (path, value) in facts.entries(BUILD_PROFILE_CONTEXT) {
        if path.len() != 4 || path[0] != "app" || path[1] != "products" {
            continue;
        }
        products += 1;
        if path[3] == "name" && matches!(value, FactValue::Text(name) if name == "default") {
            target = Some(path[2].clone());
        }
    }
    let product_bundle = match target {
        Some(index) => match facts.field(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", &index, "bundleType"],
        ) {
            Some(FactValue::Text(value)) => Some(value.clone()),
            Some(FactValue::Unknown(reason)) => {
                facts.insert(
                    BUILD_PROFILE_CONTEXT,
                    &["atomicService"],
                    FactValue::Unknown(reason),
                );
                return;
            }
            Some(FactValue::Empty) => {
                facts.insert(
                    BUILD_PROFILE_CONTEXT,
                    &["atomicService"],
                    FactValue::Unknown("the product bundleType is an empty container"),
                );
                return;
            }
            Some(FactValue::Absent) | None => None,
        },
        None if products > 0 => {
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &["atomicService"],
                FactValue::Unknown("the project has no default target product"),
            );
            return;
        }
        None => None,
    };
    let bundle_type: String = match product_bundle {
        Some(value) => value,
        None => match facts.field(APP_CONTEXT, &["app", "bundleType"]) {
            Some(FactValue::Text(value)) => value.clone(),
            Some(FactValue::Unknown(reason)) => {
                facts.insert(
                    BUILD_PROFILE_CONTEXT,
                    &["atomicService"],
                    FactValue::Unknown(reason),
                );
                return;
            }
            Some(FactValue::Empty) => {
                facts.insert(
                    BUILD_PROFILE_CONTEXT,
                    &["atomicService"],
                    FactValue::Unknown("the app bundleType is an empty container"),
                );
                return;
            }
            // The app manifest parsed and simply omits the field: the vendor
            // defaults that to `app`.
            Some(FactValue::Absent) => "app".to_string(),
            None if facts.has_context(APP_CONTEXT) => "app".to_string(),
            None => {
                facts.insert(
                    BUILD_PROFILE_CONTEXT,
                    &["atomicService"],
                    FactValue::Unknown("neither the product nor the app manifest was published"),
                );
                return;
            }
        },
    };
    let atomic = match bundle_type.as_str() {
        "atomicService" => "true",
        "app" | "shared" | "appService" | "appPlugin" | "skill" => "false",
        _ => {
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &["atomicService"],
                FactValue::Unknown("the bundle type is not a recognised value"),
            );
            return;
        }
    };
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        &["atomicService"],
        FactValue::Text(atomic.to_string()),
    );
}

/// Publish `name` at the canonical path unless the document already supplied
/// it. A nested occurrence is promoted; otherwise the load-time `fallback` is
/// used only when the build-profile context exists at all.
fn fill_canonical(
    facts: &mut ConfigFacts,
    canonical: &'static [&'static str],
    fallback: Option<&str>,
) {
    let name = canonical[0];
    let values = facts.field_values_named(BUILD_PROFILE_CONTEXT, name);
    if values.is_empty() {
        if facts.has_context(BUILD_PROFILE_CONTEXT)
            && let Some(value) = fallback
        {
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                canonical,
                FactValue::Text(value.to_string()),
            );
        }
        return;
    }
    let first = values[0];
    if values.iter().all(|value| *value == first) {
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            canonical,
            FactValue::Text(first.to_string()),
        );
        return;
    }
    // A top-level value that disagrees with a nested one is ambiguous. Publish
    // an explicit Unknown so the query view does not fall back to the load-time
    // component/API and silently pick one declaration.
    facts.insert(
        BUILD_PROFILE_CONTEXT,
        canonical,
        FactValue::Unknown("the document declares conflicting SDK field values"),
    );
}

/// The supported `modelVersion` window a load publishes.
///
/// Both bounds are facts: `MINIMUM_MODEL_VERSION` is a literal in the
/// installed `version-const.js`, and `CURRENT_MODEL_VERSION` is that build's
/// latest supported platform version (the same value the vendor's
/// `HosVersionMapper` yields, read here from the installed SDK's own
/// `sdk-pkg.json`). The citation names the bytes the bounds came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelVersionWindow {
    pub minimum: String,
    pub current: String,
    /// The lower bound's bytes (`version-const.js`).
    pub minimum_provenance: SdkFactProvenance,
    /// The upper bound's bytes (the installed SDK's `sdk-pkg.json`).
    pub current_provenance: SdkFactProvenance,
}

impl ModelVersionWindow {
    /// The window fact spelling the relation evaluator parses.
    pub fn text(&self) -> String {
        format!("{},{}", self.minimum, self.current)
    }

    /// A process-local hash of the bounds and the bytes they came from.
    ///
    /// The window is read from out-of-band toolchain files at load time; the
    /// host folds this reading into its configuration fingerprint so a changed
    /// window invalidates the snapshot instead of being served from the old
    /// revision. The numeric value is never persisted or reported.
    pub(crate) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.minimum.hash(&mut hasher);
        self.current.hash(&mut hasher);
        self.minimum_provenance.citation().hash(&mut hasher);
        self.current_provenance.citation().hash(&mut hasher);
        hasher.finish()
    }
}

/// The SDK facts one load publishes, with the digest that makes them part of a
/// cached report's identity.
#[derive(Debug, Clone, Default)]
pub struct SdkFactBuild {
    pub facts: FrozenSdkFacts,
    pub digest: String,
    pub warnings: Vec<String>,
    /// The supported `modelVersion` window, when the installed bytes published
    /// one. `None` is a missing fact, never an invented constant.
    pub model_version_window: Option<ModelVersionWindow>,
}

/// Build the production SDK facts from the project model, the published
/// build-profile text and the vendor validator.
///
/// The vendor file is read through `reader` at load time only. A missing file,
/// a moved build or a malformed matrix publishes **no row**: the rule then
/// answers `Unknown`, which is the honest answer, and the warning names the
/// file that could not be used.
pub fn build_sdk_facts(
    project: &ProjectModel,
    inputs: &Inputs,
    reader: &dyn SchemaReader,
    toolchain_root: Option<&Path>,
) -> SdkFactBuild {
    let build_profile = project.root.join("build-profile.json5");
    let build_text = inputs.text(&build_profile);
    let mut warnings = Vec::new();
    let provenance = build_text.as_ref().map(|text| {
        let digest: [u8; 32] = sha2::Sha256::digest(text.as_bytes()).into();
        SdkFactProvenance {
            file: "build-profile.json5".to_string(),
            method: "ProjectModel.sdk + runtimeOS".to_string(),
            version: project.config_digest.clone(),
            sha256: sha256_hex(&digest),
        }
    });
    let context = BUILD_PROFILE_CONTEXT;
    let mut context_facts = SdkContextFacts::unpublished(provenance);
    context_facts.api_level = project.sdk.compile.as_deref().and_then(SdkApiLevel::parse);
    context_facts.component = build_text
        .as_deref()
        .and_then(runtime_component)
        .filter(|_| project.sdk.compile.is_some());
    let mut facts = FrozenSdkFacts::new();
    let mut model_version_window = None;
    if let Some(root) = toolchain_root {
        let version = detect_version(root).unwrap_or_else(|_| "unknown".to_string());
        // The installed SDK's own identity file publishes the supported
        // compile/model version. It is a separate file from the validator, so
        // the citation names exactly the bytes each fact came from.
        let mut sdk_platform_version: Option<String> = None;
        let mut sdk_package_provenance: Option<SdkFactProvenance> = None;
        let sdk_package = root.join(SDK_PACKAGE_JSON);
        match reader.read(&sdk_package) {
            Ok(bytes) => match extract_sdk_package_versions(&bytes) {
                Some((platform, api)) => {
                    let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
                    let provenance = SdkFactProvenance {
                        file: SDK_PACKAGE_JSON.to_string(),
                        method: "sdk-pkg.json data.platformVersion/data.apiVersion"
                            .to_string(),
                        version: version.clone(),
                        sha256: sha256_hex(&digest),
                    };
                    if let Some(supported) = supported_compile_sdk(&platform, &api) {
                        context_facts.insert_matrix(
                            SUPPORTED_COMPILE_SDK_ROW,
                            SdkFactSet::new([supported], provenance.clone()),
                        );
                    }
                    sdk_package_provenance = Some(provenance);
                    sdk_platform_version = Some(platform);
                }
                None => warnings.push(format!(
                    "{}: no readable platform version; the compile-SDK and model-version rules stay Unknown",
                    sdk_package.display()
                )),
            },
            Err(error) => warnings.push(format!(
                "{}: {error}; the compile-SDK and model-version rules stay Unknown",
                sdk_package.display()
            )),
        }
        let path = root.join(VENDOR_VALIDATE_UTIL);
        // One read serves every vendor fact the same bytes carry: the API
        // matrix, the FA/Stage thresholds and the device-type classification.
        match reader.read(&path) {
            Ok(bytes) => {
                let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
                let digest = sha256_hex(&digest);
                match extract_hos_api_minimum(&bytes) {
                    Some(entries) if !entries.is_empty() && entries.len() > MAX_MATRIX_ENTRIES => {
                        warnings.push(format!(
                            "{}: the `{}` matrix holds {} entries, over the {}-entry budget; the SDK compatibility rule stays Unknown",
                            path.display(),
                            HOS_API_COMPATIBILITY_ROW,
                            entries.len(),
                            MAX_MATRIX_ENTRIES
                        ));
                    }
                    Some(entries) if !entries.is_empty() => {
                        let provenance = SdkFactProvenance {
                            file: VENDOR_VALIDATE_UTIL.to_string(),
                            method: VENDOR_MATRIX_METHOD.to_string(),
                            version: version.clone(),
                            sha256: digest.clone(),
                        };
                        context_facts.insert_minimum(
                            HOS_API_COMPATIBILITY_ROW,
                            SdkMinimumTable::new(entries, provenance),
                        );
                    }
                    _ => warnings.push(format!(
                        "{}: no readable `{}` matrix; the SDK compatibility rule stays Unknown",
                        path.display(),
                        HOS_API_COMPATIBILITY_ROW
                    )),
                }
                match extract_api_type_minimums(&bytes) {
                    Some(entries) if !entries.is_empty() => {
                        let provenance = SdkFactProvenance {
                            file: VENDOR_VALIDATE_UTIL.to_string(),
                            method: VENDOR_API_COMPATIBLE_METHOD.to_string(),
                            version: version.clone(),
                            sha256: digest.clone(),
                        };
                        context_facts.insert_threshold(
                            FA_STAGE_MINIMUM_ROW,
                            SdkThresholdTable::new(entries, provenance),
                        );
                    }
                    _ => warnings.push(format!(
                        "{}: no readable `{}` row; the FA/Stage minimum rules stay Unknown",
                        path.display(),
                        FA_STAGE_MINIMUM_ROW
                    )),
                }
                match extract_device_classes(&bytes) {
                    Some((rich, lite)) => {
                        let citation = SdkFactProvenance {
                            file: VENDOR_VALIDATE_UTIL.to_string(),
                            method: "ValidateUtil.richDeviceTypes/liteDeviceTypes".to_string(),
                            version: version.clone(),
                            sha256: digest,
                        };
                        let mut vendor = SdkContextFacts::unpublished(None);
                        vendor.insert_classification(
                            RICH_DEVICE_TYPES_ROW,
                            SdkFactSet::new(rich, citation.clone()),
                        );
                        vendor.insert_classification(
                            LITE_DEVICE_TYPES_ROW,
                            SdkFactSet::new(lite, citation),
                        );
                        facts.insert(DEVICE_CLASS_CONTEXT, vendor);
                    }
                    None => warnings.push(format!(
                        "{}: no readable rich/lite device-type classification; the collection rules stay Unknown",
                        path.display()
                    )),
                }
            }
            Err(error) => {
                warnings.push(format!(
                    "{}: {error}; the SDK compatibility rules stay Unknown",
                    path.display()
                ));
                warnings.push(format!(
                    "{}: {error}; the device-type classification stays Unknown",
                    path.display()
                ));
            }
        }
        let version_path = root.join(VENDOR_VERSION_CONST);
        match reader.read(&version_path) {
            Ok(bytes) => {
                let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
                let version_digest = sha256_hex(&digest);
                match extract_compatible_minimums(&bytes) {
                    Some((minimum, atomic)) => {
                        let provenance = SdkFactProvenance {
                            file: VENDOR_VERSION_CONST.to_string(),
                            method: VENDOR_VERSION_CONST_METHOD.to_string(),
                            version: version.clone(),
                            sha256: version_digest.clone(),
                        };
                        context_facts.insert_threshold(
                            COMPATIBLE_MINIMUM_ROW,
                            SdkThresholdTable::new(
                                [("false", minimum), ("true", atomic)],
                                provenance,
                            ),
                        );
                    }
                    None => warnings.push(format!(
                        "{}: no readable compatible-SDK minimum; the minimum rule stays Unknown",
                        version_path.display()
                    )),
                }
                // The vendor's current model version is computed from the
                // latest supported platform version; the installed SDK's own
                // `platformVersion` is that value for this build. Both bounds
                // must parse as versions before the window is published.
                match (
                    extract_minimum_model_version(&bytes),
                    sdk_platform_version.clone(),
                ) {
                    (Some(minimum), Some(current))
                        if VersionWindow::parse(&format!("{minimum},{current}")).is_ok()
                            && sdk_package_provenance.is_some() =>
                    {
                        model_version_window = Some(ModelVersionWindow {
                            minimum,
                            current,
                            minimum_provenance: SdkFactProvenance {
                                file: VENDOR_VERSION_CONST.to_string(),
                                method: "VersionConst.MINIMUM_MODEL_VERSION".to_string(),
                                version: version.clone(),
                                sha256: version_digest,
                            },
                            current_provenance: sdk_package_provenance
                                .clone()
                                .expect("checked above"),
                        });
                    }
                    _ => warnings.push(format!(
                        "{}: no readable supported model-version window; the model-version-supported rule stays Unknown",
                        version_path.display()
                    )),
                }
            }
            Err(error) => {
                warnings.push(format!(
                    "{}: {error}; the compatible-SDK minimum rule stays Unknown",
                    version_path.display()
                ));
                warnings.push(format!(
                    "{}: {error}; the model-version-supported rule stays Unknown",
                    version_path.display()
                ));
            }
        }
    }
    facts.insert(context, context_facts);
    let digest = sdk_facts_digest(&facts);
    SdkFactBuild {
        facts,
        digest,
        warnings,
        model_version_window,
    }
}

/// The SDK component the project's `runtimeOS` declares.
///
/// Every declared value must agree; a mixed set is `None` (unknown) rather than
/// the first value, because one project cannot build two components at once for
/// one rule.
fn runtime_component(text: &str) -> Option<SdkComponent> {
    let Ok(value) = json5::from_str::<serde_json::Value>(text) else {
        return None;
    };
    let mut values: Vec<&str> = Vec::new();
    collect_runtime_os(&value, &mut values);
    let first = *values.first()?;
    if values.iter().any(|value| *value != first) {
        return None;
    }
    component_from_runtime_os(first)
}

/// The SDK component a `runtimeOS` value names. An unrecognised spelling is
/// unknown rather than defaulted, because the vendor's own branch depends on
/// this value.
fn component_from_runtime_os(value: &str) -> Option<SdkComponent> {
    match value {
        "HarmonyOS" => Some(SdkComponent::Hms),
        "OpenHarmony" => Some(SdkComponent::OpenHarmony),
        _ => None,
    }
}

fn collect_runtime_os<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, item) in fields {
                if key == "runtimeOS"
                    && let Some(value) = item.as_str()
                    && !value.is_empty()
                {
                    out.push(value);
                }
                collect_runtime_os(item, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_runtime_os(item, out);
            }
        }
        _ => {}
    }
}

/// The most entries one published minimum row may hold before it is refused.
const MAX_MATRIX_ENTRIES: usize = 4096;
/// A hard parse cap: bytes past this many pairs are refused before a partial
/// table can be considered.
const MAX_PARSED_MATRIX_ENTRIES: usize = 1 << 16;

/// Parse the vendor's FA/Stage conditional minimum from
/// `ValidateUtil.apiCompatibleCheck`.
///
/// The vendor reports the *suggested* version when the configured compatible
/// level is at or below its per-branch bound; that suggestion is the oldest
/// level the branch allows, so it is the minimum this row publishes. The parser
/// is narrow: each branch must reach a `return{suggestedVersion:<digits>` before
/// the next `ApiType.` branch, and anything else publishes no row.
pub fn extract_api_type_minimums(bytes: &[u8]) -> Option<Vec<(String, SdkApiLevel)>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let fa = extract_suggested_version(text, "ApiType.FA&&", "ApiType.STAGE&&")?;
    let stage = extract_suggested_version(text, "ApiType.STAGE&&", "ApiType.FA&&")?;
    Some(vec![
        ("faMode".to_string(), fa),
        ("stageMode".to_string(), stage),
    ])
}

fn extract_suggested_version(text: &str, branch: &str, other: &str) -> Option<SdkApiLevel> {
    let start = text.find(branch)? + branch.len();
    let rest = &text[start..];
    let window = &rest[..rest.len().min(1 << 10)];
    let marker = "return{suggestedVersion:";
    let index = window.find(marker)?;
    // A marker reached only after the *other* branch began belongs to that
    // branch: this one has no `suggestedVersion` of its own. The same branch
    // name may legitimately repeat in the condition, so only the other token
    // disqualifies the window.
    if window[..index].contains(other) {
        return None;
    }
    let digits: String = window[index + marker.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok().map(SdkApiLevel)
}

/// Parse the vendor's unconditional and atomic-service compatible minimums from
/// `VersionConst`.
///
/// The values are vendor facts: the caller publishes the two API levels with the
/// file, method and digest they were read from, and no declaration repeats the
/// numbers. A missing, duplicated or malformed assignment publishes nothing.
pub fn extract_compatible_minimums(bytes: &[u8]) -> Option<(SdkApiLevel, SdkApiLevel)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let minimum = extract_version_const(text, "VersionConst.MINIMUM_COMPATIBLE_VERSION=")?;
    let atomic = extract_version_const(
        text,
        "VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION=",
    )?;
    Some((minimum, atomic))
}

/// Parse the installed SDK's `data.platformVersion` and `data.apiVersion`.
///
/// These are the SDK's own identity, not a constant hapx carries: the
/// supported compile version is derived from them by the vendor
/// (`getHosCompileVersion`), so a moved SDK moves the fact. Either field being
/// missing or malformed publishes nothing.
pub fn extract_sdk_package_versions(bytes: &[u8]) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let data = value.get("data")?;
    let platform = data.get("platformVersion")?.as_str()?;
    let api = data.get("apiVersion")?.as_str()?;
    if platform.is_empty() || api.is_empty() {
        return None;
    }
    Some((platform.to_string(), api.to_string()))
}

/// The compile SDK the installed SDK supports.
///
/// `VersionConst.getHosCompileVersion` returns the bare platform version once
/// the latest API is 26 or newer, and the `platform(api)` spelling before that.
pub fn supported_compile_sdk(platform: &str, api: &str) -> Option<String> {
    let api: u32 = api.parse().ok()?;
    Some(if api >= 26 {
        platform.to_string()
    } else {
        format!("{platform}({api})")
    })
}

/// Parse the literal `VersionConst.MINIMUM_MODEL_VERSION="5.0.0"`.
pub fn extract_minimum_model_version(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    extract_quoted_version(text, "VersionConst.MINIMUM_MODEL_VERSION=")
}

/// Parse a dotted-decimal literal assigned by `assignment`.
fn extract_quoted_version(text: &str, assignment: &str) -> Option<String> {
    let start = text.find(assignment)? + assignment.len();
    let value = text[start..].strip_prefix('"')?;
    let end = value.find('"')?;
    let version = &value[..end];
    Version::parse(version).ok()?;
    Some(version.to_string())
}

fn extract_version_const(text: &str, assignment: &str) -> Option<SdkApiLevel> {
    let start = text.find(assignment)? + assignment.len();
    let rest = &text[start..];
    let value = rest.strip_prefix('"')?;
    let end = value.find('"')?;
    SdkApiLevel::parse(&value[..end])
}

/// Parse the vendor's `hosApiCompatible=new Map([[42,41],…])` row.
///
/// The parser is deliberately narrow: it accepts only `[<digits>,<digits>]`
/// pairs inside that exact map, with optional whitespace. Anything else means
/// the bytes changed shape and publishes no facts rather than a partial table.
pub fn extract_hos_api_minimum(bytes: &[u8]) -> Option<Vec<(SdkApiLevel, SdkApiLevel)>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let needle = "hosApiCompatible=new Map([";
    let start = text.find(needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find("])")?;
    let body = &rest[..end];
    let mut entries = Vec::new();
    let mut chars = body.char_indices().peekable();
    skip_space(&mut chars);
    if chars.peek().is_none() {
        return Some(entries);
    }
    loop {
        skip_space(&mut chars);
        if chars.next().map(|(_, c)| c) != Some('[') {
            return None;
        }
        skip_space(&mut chars);
        let first = read_number(&mut chars)?;
        skip_space(&mut chars);
        if chars.next().map(|(_, c)| c) != Some(',') {
            return None;
        }
        skip_space(&mut chars);
        let second = read_number(&mut chars)?;
        skip_space(&mut chars);
        if chars.next().map(|(_, c)| c) != Some(']') {
            return None;
        }
        entries.push((SdkApiLevel(first), SdkApiLevel(second)));
        if entries.len() > MAX_PARSED_MATRIX_ENTRIES {
            return None;
        }
        skip_space(&mut chars);
        match chars.next() {
            // The body cut before `])` ends right after the last pair.
            None => break,
            // A comma must be followed by another pair; a trailing comma is a
            // shape change, not an empty tail.
            Some((_, ',')) => continue,
            // A closing array bracket is not part of the body: `find("])")`
            // already cut it. Any `]` here is an extra bracket and rejects the
            // whole row.
            Some(_) => return None,
        }
    }
    Some(entries)
}

fn skip_space(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) {
    while let Some((_, c)) = chars.peek().copied() {
        if c.is_whitespace() {
            chars.next();
        } else {
            break;
        }
    }
}

fn read_number(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Option<u32> {
    let mut digits = String::new();
    while let Some((_, c)) = chars.peek().copied() {
        if c.is_ascii_digit() {
            digits.push(c);
            chars.next();
            if digits.len() > 9 {
                return None;
            }
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Parse the vendor's `richDeviceTypes`/`liteDeviceTypes` sets.
///
/// The vendor validator owns the classification; this reader only transcribes
/// the two `new Set([...])` literals and returns nothing when either set is
/// missing, empty or no longer a plain string array. A declaration never carries
/// these names.
pub fn extract_device_classes(bytes: &[u8]) -> Option<(Vec<String>, Vec<String>)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let rich = extract_string_set(text, "richDeviceTypes")?;
    let lite = extract_string_set(text, "liteDeviceTypes")?;
    if rich.len() > MAX_MATRIX_ENTRIES || lite.len() > MAX_MATRIX_ENTRIES {
        return None;
    }
    Some((rich, lite))
}

fn extract_string_set(text: &str, name: &str) -> Option<Vec<String>> {
    let needle = format!("{name}=new Set([");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find("])")?;
    let body = &rest[..end];
    let values: Vec<String> = serde_json::from_str(&format!("[{body}]")).ok()?;
    if values.is_empty() || values.iter().any(|value| value.is_empty()) {
        return None;
    }
    Some(values)
}

/// A stable digest of the SDK facts, folded into a configuration `resultId`.
pub fn sdk_facts_digest(facts: &FrozenSdkFacts) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    let mut input = |part: &str| {
        hasher.update(part.as_bytes());
        hasher.update([0xff]);
    };
    input(OVERLAY_VOCABULARY);
    if let Some(context) = facts.context(BUILD_PROFILE_CONTEXT) {
        input("context");
        input(context.component.map_or("none", SdkComponent::name));
        input(
            &context
                .api_level
                .map_or("none".to_string(), |level| level.0.to_string()),
        );
        match context.provenance.as_ref() {
            Some(source) => input(&source.citation()),
            None => input("none"),
        }
        // The rows are the facts the rule answers from: a moved vendor build
        // can change the matrix (and its SHA-256) without changing the context
        // citation, so both the entries and each row's provenance are hashed.
        for (row, set) in context.matrix_rows() {
            input("matrix-row");
            input(row);
            for value in &set.values {
                input(value);
            }
            input(&set.provenance.citation());
        }
        for (row, table) in context.minimum_rows() {
            input("minimum-row");
            input(row);
            for (key, minimum) in &table.entries {
                input(&format!("{}->{}", key.0, minimum.0));
            }
            input(&table.provenance.citation());
        }
        // Conditional-minimum rows are facts too: the FA/Stage and
        // atomic-service thresholds can move without moving the context or the
        // API-level matrix, so their keys, levels and citations are hashed.
        for (row, table) in context.threshold_rows() {
            input("threshold-row");
            input(row);
            for (branch, minimum) in &table.entries {
                input(branch);
                input(&minimum.0.to_string());
            }
            input(&table.provenance.citation());
        }
    }
    if let Some(vendor) = facts.context(DEVICE_CLASS_CONTEXT) {
        for (row, set) in vendor.classification_rows() {
            input("classification-row");
            input(row);
            for value in &set.values {
                input(value);
            }
            input(&set.provenance.citation());
        }
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The citation of the current build-profile text a query is answered from.
pub fn build_profile_provenance(text: &str, version: &str) -> SdkFactProvenance {
    let digest: [u8; 32] = sha2::Sha256::digest(text.as_bytes()).into();
    SdkFactProvenance {
        file: "build-profile.json5".to_string(),
        method: "runtimeOS/compileSdkVersion".to_string(),
        version: version.to_string(),
        sha256: sha256_hex(&digest),
    }
}

/// The SDK view a query evaluates against: the window (component and API
/// level) is read from the **current** build-profile facts, so an unsaved edit
/// is what the rule sees; the matrix rows and their citations are the load-time
/// facts the producer read from the installation.
///
/// A field the document does not declare falls back to the frozen load-time
/// value, which keeps a query answerable when the project model resolved the
/// SDK but the configuration text was not published.
pub struct QuerySdkFacts<'a> {
    pub frozen: &'a dyn SdkFactSource,
    pub config: &'a ConfigFacts,
    /// The citation of the current build-profile text, when the query's
    /// document is that text. Hovering an unsaved window fact must not cite the
    /// load-time digest.
    pub current: Option<SdkFactProvenance>,
}

impl SdkFactSource for QuerySdkFacts<'_> {
    fn component(&self, context: &str) -> Option<SdkComponent> {
        if context == BUILD_PROFILE_CONTEXT {
            match self.config.field(BUILD_PROFILE_CONTEXT, RUNTIME_OS_PATH) {
                Some(FactValue::Text(value)) => return component_from_runtime_os(value),
                // An explicit `Unknown` (a conflict) must not fall back to the
                // load-time component: that would answer from a different
                // declaration than the one the user is editing.
                Some(_) => return None,
                None => {}
            }
        }
        self.frozen.component(context)
    }

    fn api_level(&self, context: &str) -> Option<SdkApiLevel> {
        if context == BUILD_PROFILE_CONTEXT {
            match self.config.field(BUILD_PROFILE_CONTEXT, COMPILE_SDK_PATH) {
                Some(FactValue::Text(value)) => return SdkApiLevel::parse(value),
                Some(_) => return None,
                None => {}
            }
        }
        self.frozen.api_level(context)
    }

    fn matrix(&self, context: &str, row: &str) -> Option<SdkFactSet> {
        self.frozen.matrix(context, row)
    }

    fn minimum(&self, context: &str, row: &str) -> Option<SdkMinimumTable> {
        self.frozen.minimum(context, row)
    }

    fn threshold(&self, context: &str, row: &str) -> Option<SdkThresholdTable> {
        self.frozen.threshold(context, row)
    }

    fn classification(&self, context: &str, row: &str) -> Option<SdkFactSet> {
        self.frozen.classification(context, row)
    }

    fn provenance(&self, context: &str) -> Option<SdkFactProvenance> {
        if context == BUILD_PROFILE_CONTEXT {
            let from_current_component = self
                .config
                .field(BUILD_PROFILE_CONTEXT, RUNTIME_OS_PATH)
                .is_some();
            let from_current_api = self
                .config
                .field(BUILD_PROFILE_CONTEXT, COMPILE_SDK_PATH)
                .is_some();
            if from_current_component && from_current_api {
                return self
                    .current
                    .clone()
                    .or_else(|| self.frozen.provenance(context));
            }
            // A mixed window (one field from the document, one from the load)
            // has no single citation; claiming the current text for both would
            // misattribute the load-time half.
            if from_current_component || from_current_api {
                return None;
            }
        }
        self.frozen.provenance(context)
    }

    fn unknown_reason(&self, context: &str, fact: &str) -> Option<String> {
        if context != BUILD_PROFILE_CONTEXT {
            return None;
        }
        let path = match fact {
            "component" => RUNTIME_OS_PATH,
            "api" => COMPILE_SDK_PATH,
            _ => return None,
        };
        match self.config.field(context, path) {
            Some(FactValue::Unknown(reason)) => Some((*reason).to_string()),
            _ => None,
        }
    }
}

/// What an overlay rule decided, in family-neutral shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayOutcome {
    Relation(RelationOutcome),
    Sdk(SdkOutcome),
    Collection(RuleOutcome),
    Path(RuleOutcome),
}

impl OverlayOutcome {
    pub fn name(&self) -> &'static str {
        match self {
            OverlayOutcome::Relation(outcome) => outcome.name(),
            OverlayOutcome::Sdk(outcome) => outcome.name(),
            OverlayOutcome::Collection(outcome) | OverlayOutcome::Path(outcome) => outcome.name(),
        }
    }

    pub fn is_violation(&self) -> bool {
        match self {
            OverlayOutcome::Relation(RelationOutcome::Violated { .. }) => true,
            OverlayOutcome::Relation(_) => false,
            OverlayOutcome::Sdk(outcome) => outcome.is_violation(),
            OverlayOutcome::Collection(outcome) | OverlayOutcome::Path(outcome) => {
                outcome.is_violation()
            }
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            OverlayOutcome::Relation(RelationOutcome::Violated { detail }) => Some(detail),
            OverlayOutcome::Relation(_) => None,
            OverlayOutcome::Sdk(outcome) => outcome.diagnostic_message(),
            OverlayOutcome::Collection(outcome) | OverlayOutcome::Path(outcome) => outcome.detail(),
        }
    }

    pub fn unknown_reason(&self) -> Option<&str> {
        match self {
            OverlayOutcome::Relation(RelationOutcome::Unknown { reason }) => Some(reason),
            OverlayOutcome::Relation(_) => None,
            OverlayOutcome::Sdk(SdkOutcome::Unknown { reason }) => Some(reason),
            OverlayOutcome::Sdk(_) => None,
            OverlayOutcome::Collection(outcome) | OverlayOutcome::Path(outcome) => {
                outcome.unknown_reason()
            }
        }
    }
}

/// One evaluated overlay rule, anchored on the document range the protocol
/// layer should report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayFinding {
    pub rule_id: &'static str,
    pub family: SemanticFamily,
    pub role: ConfigRole,
    /// The declared field (or the rule's anchor) this finding is about.
    pub field: FieldRef,
    /// The resolved key path: equal to `field.path` except for a wildcard rule,
    /// where it carries the actual array index the finding is anchored on.
    pub path: Vec<String>,
    pub origin: super::overlay::RuleOrigin,
    pub outcome: OverlayOutcome,
    /// Where the facts that produced the verdict came from, when the producer
    /// recorded them. A window assembled from two vendor files carries two
    /// citations, in source order.
    pub provenances: Vec<SdkFactProvenance>,
    /// The range of the field's value, or its nearest enclosing value when the
    /// field is absent.
    pub range: TextRange,
    /// The other operand a definition request should navigate to, when one
    /// exists.
    pub counterpart: Option<FieldRef>,
}

impl OverlayFinding {
    pub fn diagnostic_code(&self) -> &'static str {
        match self.family {
            SemanticFamily::Relation => RELATION_RULES
                .iter()
                .find(|rule| rule.id == self.rule_id)
                .map_or(
                    "config-relation-rule",
                    RelationRuleDescriptor::diagnostic_code,
                ),
            SemanticFamily::Collection => COLLECTION_RULES
                .iter()
                .find(|rule| rule.id == self.rule_id)
                .map_or(
                    "config-collection-rule",
                    CollectionRuleDescriptor::diagnostic_code,
                ),
            SemanticFamily::Path => "config-path-rule",
            _ => SDK_RULES
                .iter()
                .find(|rule| rule.id == self.rule_id)
                .map_or("config-sdk-rule", SdkRuleDescriptor::diagnostic_code),
        }
    }

    /// The stable diagnostic message: the rule's own identity, the proven
    /// detail and the citations, never a guessed vendor claim.
    pub fn diagnostic_message(&self) -> Option<String> {
        let detail = self.outcome.detail()?;
        let mut message = format!("`{}`: {detail}", self.rule_id);
        message.push_str(&format!(" — rule: {}", self.origin.citation()));
        for provenance in &self.provenances {
            message.push_str(&format!(" — facts: {}", provenance.citation()));
        }
        message.push_str(&format!(
            " — field: {}:{}",
            self.field.context,
            self.path.join(".")
        ));
        Some(message)
    }

    /// One markdown block for a hover: the verdict, the rule identity and the
    /// facts it read.
    pub fn hover_text(&self) -> String {
        let state = match &self.outcome {
            OverlayOutcome::Relation(RelationOutcome::Satisfied) => "satisfied".to_string(),
            OverlayOutcome::Relation(RelationOutcome::Violated { detail }) => {
                format!("violated — {detail}")
            }
            OverlayOutcome::Relation(RelationOutcome::Unknown { reason }) => {
                format!("unknown — {reason}")
            }
            OverlayOutcome::Sdk(SdkOutcome::Satisfied) => "satisfied".to_string(),
            OverlayOutcome::Sdk(SdkOutcome::NotApplicable { detail }) => {
                format!("not applicable — {detail}")
            }
            OverlayOutcome::Sdk(SdkOutcome::Violated { detail }) => {
                format!("violated — {detail}")
            }
            OverlayOutcome::Sdk(SdkOutcome::Unknown { reason }) => {
                format!("unknown — {reason}")
            }
            OverlayOutcome::Collection(outcome) | OverlayOutcome::Path(outcome) => match outcome {
                RuleOutcome::Satisfied => "satisfied".to_string(),
                RuleOutcome::NotApplicable { detail } => {
                    format!("not applicable — {detail}")
                }
                RuleOutcome::Violated { detail } => format!("violated — {detail}"),
                RuleOutcome::Unknown { reason } => format!("unknown — {reason}"),
            },
        };
        let mut text = format!("**{}** ({}): {state}", self.rule_id, self.family.token());
        text.push_str(&format!("\n\n- rule: {}", self.origin.citation()));
        for provenance in &self.provenances {
            text.push_str(&format!("\n- facts: {}", provenance.citation()));
        }
        text.push_str(&format!(
            "\n- field: {}:{}",
            self.field.context,
            self.path.join(".")
        ));
        if let Some(counterpart) = self.counterpart {
            text.push_str(&format!(
                "\n- counterpart: {}",
                describe_field(&counterpart)
            ));
        }
        text
    }
}

fn describe_field(field: &FieldRef) -> String {
    format!("{}:{}", field.context, field.path.join("."))
}

/// Evaluate every production rule scoped to `role` against `facts` and `sdk`.
///
/// A declaration that fails its own meta-validation is skipped with an explicit
/// finding? No: it is a build-time defect, and the caller's declarations are
/// pinned by tests. The evaluator therefore only returns well-formed findings;
/// an invalid shipped declaration is a test failure, not a user-visible state.
pub fn findings(
    role: ConfigRole,
    parsed: &ConfigDocument,
    facts: &ConfigFacts,
    sdk: &dyn SdkFactSource,
    limits: &RelationLimits,
) -> Vec<OverlayFinding> {
    let cst = parsed.cst();
    let mut findings = Vec::new();
    for rule in RELATION_RULES.iter().filter(|rule| rule.role == role) {
        let Ok(outcome) = evaluate_relation(rule, facts, limits) else {
            continue;
        };
        let counterpart = match &rule.spec {
            RelationSpec::Equal { right, .. } => Some(*right),
            RelationSpec::VersionInRange { window, .. } => Some(*window),
        };
        let cited = match &rule.spec {
            RelationSpec::Equal { left, .. } => left,
            RelationSpec::VersionInRange { window, .. } => window,
        };
        findings.push(OverlayFinding {
            rule_id: rule.id,
            family: SemanticFamily::Relation,
            role,
            field: relation_field(&rule.spec),
            origin: rule.origin,
            outcome: OverlayOutcome::Relation(outcome),
            provenances: facts.provenances(cited),
            path: static_path(relation_field(&rule.spec).path),
            range: range_for(cst, relation_field(&rule.spec).path),
            counterpart,
        });
    }
    for rule in SDK_RULES.iter().filter(|rule| rule.applies_to_role(role)) {
        let Ok(verdict) =
            crate::config_lang::schema::overlay::evaluate_sdk(rule, role, facts, sdk, limits)
        else {
            continue;
        };
        findings.push(OverlayFinding {
            rule_id: rule.id,
            family: SemanticFamily::Sdk,
            role,
            field: rule.field,
            origin: rule.origin,
            outcome: OverlayOutcome::Sdk(verdict.outcome),
            provenances: verdict.provenance.into_iter().collect(),
            path: static_path(rule.field.path),
            range: range_for(cst, rule.field.path),
            counterpart: match rule.allowed {
                SdkAllowedSource::MatrixMinimum { by, .. } => Some(by),
                _ => None,
            },
        });
    }
    for rule in COLLECTION_RULES.iter().filter(|rule| rule.role == role) {
        let Ok(verdicts) = evaluate_collections(rule, role, facts, sdk, limits) else {
            continue;
        };
        for verdict in verdicts {
            let field = verdict.field.unwrap_or(rule.anchor);
            // One finding per offending member: two bad abilities (or two
            // duplicates) are two diagnostics and two hovers, not one anchored
            // on the first. A rule that could not resolve a member anchors on
            // the declared collection instead.
            let anchors = if verdict.anchors.is_empty() {
                vec![static_path(rule.anchor.path)]
            } else {
                verdict.anchors.clone()
            };
            for path in anchors {
                findings.push(OverlayFinding {
                    rule_id: rule.id,
                    family: SemanticFamily::Collection,
                    role,
                    field,
                    path: path.clone(),
                    origin: rule.origin,
                    outcome: OverlayOutcome::Collection(verdict.outcome.clone()),
                    provenances: Vec::new(),
                    range: range_for_path(cst, &path),
                    counterpart: None,
                });
            }
        }
    }
    findings.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then_with(|| left.range.end().cmp(&right.range.end()))
            .then_with(|| left.rule_id.cmp(right.rule_id))
    });
    findings
}

fn evaluate_relation(
    rule: &RelationRuleDescriptor,
    facts: &ConfigFacts,
    limits: &RelationLimits,
) -> Result<RelationOutcome, super::overlay::DescriptorError> {
    rule.validate()?;
    Ok(crate::config_lang::schema::overlay::evaluate(
        &rule.spec, facts, limits,
    ))
}

fn relation_field(spec: &RelationSpec) -> FieldRef {
    match spec {
        RelationSpec::Equal { left, .. } => *left,
        RelationSpec::VersionInRange { value, .. } => *value,
    }
}

/// A declared static path as the resolved owned form.
fn static_path(path: &[&'static str]) -> Vec<String> {
    path.iter().map(|segment| (*segment).to_string()).collect()
}

/// The range of `path` in `cst`, or the nearest enclosing value's range.
fn range_for(cst: &Cst, path: &[&'static str]) -> TextRange {
    let path = static_path(path);
    range_for_path(cst, &path)
}

/// The range of an owned key path, or the nearest enclosing value's range.
fn range_for_path(cst: &Cst, path: &[String]) -> TextRange {
    if let Some(node) = cst.value_at_path(path) {
        return cst.node_range(node);
    }
    for end in (0..path.len()).rev() {
        if let Some(node) = cst.value_at_path(&path[..end]) {
            return cst.node_range(node);
        }
    }
    cst.root_value()
        .map(|node| cst.node_range(node))
        .unwrap_or_else(|| TextRange::empty(TextSize::from(0)))
}

/// The completion candidates an overlay finding offers at `offset`.
///
/// Only a published row can offer values; an unpublished or unknown fact offers
/// nothing, exactly as the schema stage does not guess an enum whose source
/// failed to load. A resource-type rule offers only its declared kind in the
/// `$kind:` type segment, so the completion cannot suggest a kind the rule
/// rejects.
pub struct OverlayCandidates {
    pub values: Vec<(String, String)>,
    /// The document range the client must replace: the value (or only the
    /// `$kind:` segment) the candidate stands for.
    pub replace: TextRange,
}

pub fn completion_values(
    finding: &OverlayFinding,
    offset: crate::text::TextPosition,
    value: &str,
    value_start: crate::text::TextPosition,
    sdk: &dyn SdkFactSource,
) -> Option<OverlayCandidates> {
    if let Some(rule) = SDK_RULES.iter().find(|rule| rule.id == finding.rule_id) {
        return completion_for_rule(rule, finding, offset, value, value_start, sdk);
    }
    // The ability resource-kind conventions live in the collection family now
    // that they cover every ability, so completion must read that table too:
    // otherwise the `$media:`/`$color:` kind segment would fall back to the
    // generic resource list.
    let rule = COLLECTION_RULES
        .iter()
        .find(|rule| rule.id == finding.rule_id)?;
    let CollectionSpec::EveryElementResource { kind, .. } = rule.spec else {
        return None;
    };
    resource_kind_candidates(rule.id, kind, finding, offset, value, value_start)
}

/// The candidate set for one explicit rule. [`completion_values`] resolves the
/// shipped rule by id; this entry lets a test drive a declaration without
/// adding a production rule to the shipped table.
pub fn completion_for_rule(
    rule: &SdkRuleDescriptor,
    finding: &OverlayFinding,
    offset: crate::text::TextPosition,
    value: &str,
    value_start: crate::text::TextPosition,
    sdk: &dyn SdkFactSource,
) -> Option<OverlayCandidates> {
    if offset < finding.range.start() || offset > finding.range.end() {
        return None;
    }
    match rule.allowed {
        SdkAllowedSource::MatrixRow(row) | SdkAllowedSource::PublishedVersion(row) => {
            sdk.matrix(rule.field.context, row).map(|set| {
                let values = set
                    .values
                    .into_iter()
                    .map(|value| {
                        (
                            value,
                            format!(
                                "`{}` allows this value ({})",
                                rule.id,
                                set.provenance.citation()
                            ),
                        )
                    })
                    .collect();
                OverlayCandidates {
                    values,
                    replace: TextRange::new(
                        value_start,
                        value_start
                            + text_size::TextSize::from(
                                u32::try_from(value.len()).unwrap_or(u32::MAX),
                            ),
                    ),
                }
            })
        }
        SdkAllowedSource::ResourceType(expected) => {
            resource_kind_candidates(rule.id, expected, finding, offset, value, value_start)
        }
        SdkAllowedSource::MatrixMinimum { .. } | SdkAllowedSource::ConditionalMinimum { .. } => {
            None
        }
    }
}

/// The candidates a resource-kind rule offers in the `$kind:` type segment.
///
/// The kind segment is the only part such a rule constrains. A caret in the
/// reference name is the resource layer's answer (declared names of that kind).
/// In the type segment the rule owns the answer even when it has no
/// replacement, so a kind the rule rejects cannot be offered by the generic
/// resource completion. A caret on the `$` itself is not the kind segment; the
/// resource layer answers there.
fn resource_kind_candidates(
    rule_id: &str,
    expected: ResourceKind,
    finding: &OverlayFinding,
    offset: crate::text::TextPosition,
    value: &str,
    value_start: crate::text::TextPosition,
) -> Option<OverlayCandidates> {
    if offset < finding.range.start() || offset > finding.range.end() {
        return None;
    }
    let rest = value.strip_prefix('$')?;
    let type_start = value_start + text_size::TextSize::from(1);
    let (kind, type_end) = match rest.split_once(':') {
        Some((kind, _name)) => {
            let end = type_start
                + text_size::TextSize::from(u32::try_from(kind.len()).unwrap_or(u32::MAX));
            (kind, end)
        }
        None => (
            rest,
            value_start + text_size::TextSize::from(u32::try_from(value.len()).unwrap_or(u32::MAX)),
        ),
    };
    if offset < type_start || offset > type_end {
        return None;
    }
    let values = if kind == expected.token() {
        Vec::new()
    } else {
        vec![(
            expected.token().to_string(),
            format!("`{rule_id}` requires a `${}:` reference", expected.token()),
        )]
    };
    Some(OverlayCandidates {
        values,
        replace: TextRange::new(type_start, type_end),
    })
}

/// The path of a finding's counterpart, for a definition request.
pub fn definition_target(finding: &OverlayFinding) -> Option<FieldRef> {
    finding.counterpart
}

/// The configuration document path each fact context names.
pub fn context_path(root: &Path, context: &str) -> Option<PathBuf> {
    match context {
        HVIGOR_CONFIG_CONTEXT => Some(root.join("hvigor/hvigor-config.json5")),
        OH_PACKAGE_CONTEXT => Some(root.join("oh-package.json5")),
        BUILD_PROFILE_CONTEXT => Some(root.join("build-profile.json5")),
        APP_CONTEXT => Some(root.join("AppScope/app.json5")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigDialect;
    use crate::config_lang::schema::overlay::{
        ApiLevelWindow, ComponentGuard, FactValue, FieldRef, ResourceKind, SdkAllowedSource,
        SdkFactSet, SdkFactSource, SdkRuleDescriptor, SdkThresholdTable,
    };
    use crate::config_lang::syntax::ConfigDocument;
    use crate::project::SdkVersions;
    use std::sync::Arc;

    const BUILD_PROFILE: &str = r#"{
        "app": {
            "products": [
                { "name": "default", "compatibleSdkVersion": "5.0.0(41)", "runtimeOS": "HarmonyOS" }
            ]
        },
        "compileSdkVersion": "5.0.0(42)"
    }"#;

    fn parse(text: &str) -> ConfigDocument {
        ConfigDocument::parse(text, ConfigDialect::Json5)
    }

    fn sdk_with(component: Option<SdkComponent>, level: Option<SdkApiLevel>) -> FrozenSdkFacts {
        let mut context = SdkContextFacts::unpublished(None);
        context.component = component;
        context.api_level = level;
        let mut facts = FrozenSdkFacts::new();
        facts.insert(BUILD_PROFILE_CONTEXT, context);
        facts
    }

    #[test]
    fn the_vendor_matrix_parser_reads_only_its_own_row_and_rejects_partial_data() {
        let bytes = br#"var x=1;ValidateUtil.hosApiCompatible=new Map([[42,41],[43,41],[44, 42]]);exports.ValidateUtil=x;"#;
        let table = extract_hos_api_minimum(bytes).expect("the map is readable");
        assert_eq!(
            table,
            vec![
                (SdkApiLevel(42), SdkApiLevel(41)),
                (SdkApiLevel(43), SdkApiLevel(41)),
                (SdkApiLevel(44), SdkApiLevel(42)),
            ]
        );
        // A truncated or differently-shaped map publishes nothing rather than a
        // partial table.
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41],[43").is_none());
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,x]])").is_none());
        // A single pair with the normal closing sequence is still accepted.
        assert_eq!(
            extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41]]);"),
            Some(vec![(SdkApiLevel(42), SdkApiLevel(41))])
        );
        // Trailing garbage after a complete pair rejects the whole row.
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41],oops])").is_none());
        // A missing comma between pairs is a shape change.
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41][43,42]]);").is_none());
        // One extra `]` before `)` is rejected; `find("])")` already cut the
        // one bracket the map syntax requires.
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41]]]);").is_none());
        // A trailing comma is not a valid pair separator tail.
        assert!(extract_hos_api_minimum(b"hosApiCompatible=new Map([[42,41],]);").is_none());
        assert!(extract_hos_api_minimum(b"nothing here").is_none());
    }

    #[test]
    fn the_flattening_keeps_contexts_arrays_nulls_and_unicode() {
        let facts = config_facts([
            ConfigFactDocument {
                context: HVIGOR_CONFIG_CONTEXT,
                text: r#"{ "modelVersion": "5.0.0", "unicode": "版本", "empty": null }"#,
            },
            ConfigFactDocument {
                context: OH_PACKAGE_CONTEXT,
                text: r#"{ "modelVersion": "5.0.0", "list": ["a", "b"] }"#,
            },
        ]);
        assert_eq!(
            facts.value(&FieldRef::new(HVIGOR_CONFIG_CONTEXT, &["unicode"])),
            FactValue::Text("版本".to_string())
        );
        assert_eq!(
            facts.value(&FieldRef::new(HVIGOR_CONFIG_CONTEXT, &["empty"])),
            FactValue::Absent
        );
        assert_eq!(
            facts.value(&FieldRef::new(OH_PACKAGE_CONTEXT, &["list", "1"])),
            FactValue::Text("b".to_string())
        );
        // A field the flattening did not enumerate is unknown, not absent.
        assert!(matches!(
            facts.value(&FieldRef::new(OH_PACKAGE_CONTEXT, &["missing"])),
            FactValue::Unknown(_)
        ));
        // An unparseable document contributes no context at all.
        let broken = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: "{ \"app\": ",
        }]);
        assert!(matches!(
            broken.value(&FieldRef::new(APP_CONTEXT, &["app"])),
            FactValue::Unknown(_)
        ));
    }

    #[test]
    fn a_nested_version_is_promoted_only_when_it_is_unambiguous() {
        let single = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{ "app": { "products": [
                { "name": "default", "compatibleSdkVersion": "5.0.0(41)" }
            ] } }"#,
        }]);
        let mut facts = single;
        fill_canonical(&mut facts, COMPATIBLE_SDK_PATH, Some("5.0.0(40)"));
        assert_eq!(
            facts.value(&FieldRef::new(
                BUILD_PROFILE_CONTEXT,
                &["compatibleSdkVersion"]
            )),
            FactValue::Text("5.0.0(41)".to_string())
        );

        // Two products that disagree cannot pick one; the canonical fact is
        // explicitly unknown, not the first array element or the load value.
        let mut multiple = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{ "app": { "products": [
                { "name": "default", "compatibleSdkVersion": "5.0.0(41)" },
                { "name": "other", "compatibleSdkVersion": "5.0.0(40)" }
            ] } }"#,
        }]);
        fill_canonical(&mut multiple, COMPATIBLE_SDK_PATH, Some("5.0.0(42)"));
        assert!(matches!(
            multiple.value(&FieldRef::new(
                BUILD_PROFILE_CONTEXT,
                &["compatibleSdkVersion"]
            )),
            FactValue::Unknown(_)
        ));
    }

    #[test]
    fn a_later_merge_replaces_the_older_value() {
        let mut facts = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{ "app": { "icon": "$media:first" } }"#,
        }]);
        merge_document(
            &mut facts,
            BUILD_PROFILE_CONTEXT,
            r#"{ "app": { "icon": "$media:second" } }"#,
        );
        assert_eq!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["app", "icon"])),
            FactValue::Text("$media:second".to_string())
        );
    }

    fn project() -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/c/project"),
            workspace_uri: "file:///c/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions {
                compile: Some("5.0.0(42)".to_string()),
                compatible: Some("5.0.0(41)".to_string()),
                target: None,
            },
            issues: Vec::new(),
            config_digest: "digest".to_string(),
        }
    }

    #[test]
    fn the_production_producer_publishes_component_api_level_and_the_vendor_row() {
        let mut inputs = Inputs::new();
        inputs.set_file(
            Path::new("/c/project/build-profile.json5"),
            Arc::<str>::from(BUILD_PROFILE),
            None,
            None,
        );
        let mut reader = crate::config_lang::schema::MemSchemaReader::new();
        let root = Path::new("/c/deveco/api-1.0-ide-26.0.0.851");
        reader.insert(
            root.join(VENDOR_VALIDATE_UTIL),
            br#"ValidateUtil.hosApiCompatible=new Map([[42,41]]);static apiCompatibleCheck(e,i,t){if((null==t?void 0:t.getApiType())===ApiType.FA&&i.getCompatibleApiVersion()<=7)return{suggestedVersion:8};if((null==t?void 0:t.getApiType())===ApiType.STAGE&&i.getCompatibleApiVersion()<=8)return{suggestedVersion:9};}ValidateUtil.richDeviceTypes=new Set(["phone"]);ValidateUtil.liteDeviceTypes=new Set(["router"]);"#.to_vec(),
        );
        reader.insert(
            root.join(VENDOR_VERSION_CONST),
            br#"VersionConst.MINIMUM_COMPATIBLE_VERSION="4.0.0(10)",VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION="4.1.0(11)",VersionConst.MINIMUM_MODEL_VERSION="5.0.0";"#.to_vec(),
        );
        reader.insert(
            root.join(SDK_PACKAGE_JSON),
            br#"{"data":{"platformVersion":"26.0.0","apiVersion":"26"}}"#.to_vec(),
        );
        let build = build_sdk_facts(&project(), &inputs, &reader, Some(root));
        assert!(build.warnings.is_empty(), "{:?}", build.warnings);
        let facts = &build.facts;
        assert_eq!(
            facts.component(BUILD_PROFILE_CONTEXT),
            Some(SdkComponent::Hms)
        );
        assert_eq!(
            facts.api_level(BUILD_PROFILE_CONTEXT),
            Some(SdkApiLevel(42))
        );
        let row = facts
            .minimum(BUILD_PROFILE_CONTEXT, HOS_API_COMPATIBILITY_ROW)
            .expect("the vendor row is published");
        assert_eq!(row.minimum_for(SdkApiLevel(42)), Some(SdkApiLevel(41)));
        assert_eq!(row.provenance.file, VENDOR_VALIDATE_UTIL);
        assert_eq!(row.provenance.method, VENDOR_MATRIX_METHOD);
        assert_eq!(row.provenance.version, "26.0.0.851");
        assert_eq!(row.provenance.sha256.len(), 64);
        let rich = facts
            .classification(DEVICE_CLASS_CONTEXT, RICH_DEVICE_TYPES_ROW)
            .expect("the vendor classification is published");
        assert_eq!(rich.values, vec!["phone".to_string()]);
        assert_eq!(
            rich.provenance.method,
            "ValidateUtil.richDeviceTypes/liteDeviceTypes"
        );
        let supported = facts
            .matrix(BUILD_PROFILE_CONTEXT, SUPPORTED_COMPILE_SDK_ROW)
            .expect("the installed supported compile version is published");
        assert_eq!(supported.values, vec!["26.0.0".to_string()]);
        assert_eq!(supported.provenance.file, SDK_PACKAGE_JSON);
        assert_eq!(supported.provenance.sha256.len(), 64);
        let window = build
            .model_version_window
            .as_ref()
            .expect("the supported model window is published");
        assert_eq!(window.text(), "5.0.0,26.0.0");
        assert_eq!(window.minimum_provenance.file, VENDOR_VERSION_CONST);
        assert_eq!(window.minimum_provenance.sha256.len(), 64);
        assert_eq!(window.current_provenance.file, SDK_PACKAGE_JSON);
        assert_eq!(window.current_provenance.sha256.len(), 64);
        assert!(!build.digest.is_empty());
    }

    #[test]
    fn a_matrix_over_the_producer_budget_is_not_published() {
        let pairs: Vec<String> = (0..=MAX_MATRIX_ENTRIES)
            .map(|level| format!("[{level},41]"))
            .collect();
        let script = format!(
            "ValidateUtil.hosApiCompatible=new Map([{}]);",
            pairs.join(",")
        );
        let mut inputs = Inputs::new();
        inputs.set_file(
            Path::new("/c/project/build-profile.json5"),
            Arc::<str>::from(BUILD_PROFILE),
            None,
            None,
        );
        let mut reader = crate::config_lang::schema::MemSchemaReader::new();
        reader.insert(
            Path::new("/c/deveco/api-1.0-ide-26.0.0.851").join(VENDOR_VALIDATE_UTIL),
            script.into_bytes(),
        );
        let build = build_sdk_facts(
            &project(),
            &inputs,
            &reader,
            Some(Path::new("/c/deveco/api-1.0-ide-26.0.0.851")),
        );
        assert!(
            build
                .warnings
                .iter()
                .any(|warning| warning.contains("over the 4096-entry budget")),
            "{:?}",
            build.warnings
        );
        assert!(
            build
                .facts
                .minimum(BUILD_PROFILE_CONTEXT, HOS_API_COMPATIBILITY_ROW)
                .is_none()
        );
    }

    #[test]
    fn a_missing_vendor_file_or_matrix_publishes_no_row_and_says_so() {
        let mut inputs = Inputs::new();
        inputs.set_file(
            Path::new("/c/project/build-profile.json5"),
            Arc::<str>::from(BUILD_PROFILE),
            None,
            None,
        );
        let reader = crate::config_lang::schema::MemSchemaReader::new();
        let build = build_sdk_facts(
            &project(),
            &inputs,
            &reader,
            Some(Path::new("/c/deveco/api-1.0-ide-26.0.0.851")),
        );
        // The missing validator file is three facts: the SDK matrix/threshold
        // rules and the device-type classification; the missing version file
        // is the compatible-SDK minimum.
        assert_eq!(build.warnings.len(), 5, "{:?}", build.warnings);
        for expected in [
            "SDK compatibility rules stay Unknown",
            "device-type classification stays Unknown",
            "compatible-SDK minimum rule stays Unknown",
            "compile-SDK and model-version rules stay Unknown",
            "model-version-supported rule stays Unknown",
        ] {
            assert!(
                build
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(expected)),
                "missing `{expected}`: {:?}",
                build.warnings
            );
        }
        assert!(
            build
                .facts
                .minimum(BUILD_PROFILE_CONTEXT, HOS_API_COMPATIBILITY_ROW)
                .is_none()
        );
        // The component and API level are still published: only the missing row
        // is unknown.
        assert_eq!(
            build.facts.component(BUILD_PROFILE_CONTEXT),
            Some(SdkComponent::Hms)
        );
    }

    #[test]
    fn a_document_role_only_sees_the_rules_declared_for_it() {
        let facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: r#"{ "app": { "icon": "$media:icon", "label": "$string:name" } }"#,
        }]);
        let sdk = FrozenSdkFacts::new();
        let app_findings = super::findings(
            ConfigRole::AppManifest,
            &parse(r#"{ "app": { "icon": "$media:icon", "label": "$string:name" } }"#),
            &facts,
            &sdk,
            &RelationLimits::default(),
        );
        assert!(
            app_findings
                .iter()
                .any(|finding| finding.rule_id == "app-icon-media/1")
        );
        let module_findings = super::findings(
            ConfigRole::ModuleManifest,
            &parse(r#"{ "module": { "pages": "$profile:main_pages" } }"#),
            &facts,
            &sdk,
            &RelationLimits::default(),
        );
        assert!(
            module_findings
                .iter()
                .all(|finding| finding.role == ConfigRole::ModuleManifest)
        );
        assert!(
            !module_findings
                .iter()
                .any(|finding| finding.rule_id == "app-icon-media/1")
        );
    }

    #[test]
    fn resource_type_rules_prove_the_kind_and_never_call_a_missing_fact_a_violation() {
        let text = r#"{ "app": { "icon": "$media:icon", "label": "$string:name" } }"#;
        let parsed = parse(text);
        let facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text,
        }]);
        let sdk = FrozenSdkFacts::new();
        let findings = super::findings(
            ConfigRole::AppManifest,
            &parsed,
            &facts,
            &sdk,
            &RelationLimits::default(),
        );
        assert_eq!(
            findings
                .iter()
                .find(|finding| finding.rule_id == "app-icon-media/1")
                .map(|finding| finding.outcome.name()),
            Some("satisfied")
        );
        assert_eq!(
            findings
                .iter()
                .find(|finding| finding.rule_id == "app-label-string/1")
                .map(|finding| finding.outcome.name()),
            Some("satisfied")
        );

        // The wrong kind is proven, not guessed.
        let wrong = r#"{ "app": { "icon": "$string:icon" } }"#;
        let wrong_facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: wrong,
        }]);
        let wrong_findings = super::findings(
            ConfigRole::AppManifest,
            &parse(wrong),
            &wrong_facts,
            &sdk,
            &RelationLimits::default(),
        );
        let icon = wrong_findings
            .iter()
            .find(|finding| finding.rule_id == "app-icon-media/1")
            .expect("the icon rule applies");
        assert!(icon.outcome.is_violation());
        assert!(
            icon.outcome
                .detail()
                .is_some_and(|detail| detail.contains("media"))
        );

        // A placeholder cannot be resolved: unknown, never a violation.
        let placeholder = r#"{ "app": { "icon": "${media.icon}" } }"#;
        let placeholder_facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: placeholder,
        }]);
        let placeholder_findings = super::findings(
            ConfigRole::AppManifest,
            &parse(placeholder),
            &placeholder_facts,
            &sdk,
            &RelationLimits::default(),
        );
        let icon = placeholder_findings
            .iter()
            .find(|finding| finding.rule_id == "app-icon-media/1")
            .expect("the icon rule applies");
        assert_eq!(icon.outcome.name(), "unknown");

        // A plain string is not a resource reference at all: the rule is not
        // applicable, and the Schema's pattern keeps its own diagnostic.
        let plain = r#"{ "app": { "icon": "icon" } }"#;
        let plain_facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: plain,
        }]);
        let plain_findings = super::findings(
            ConfigRole::AppManifest,
            &parse(plain),
            &plain_facts,
            &sdk,
            &RelationLimits::default(),
        );
        let icon = plain_findings
            .iter()
            .find(|finding| finding.rule_id == "app-icon-media/1")
            .expect("the icon rule applies");
        assert_eq!(icon.outcome.name(), "not-applicable");
    }

    #[test]
    fn the_relation_rule_reads_both_documents_and_keeps_the_counterpart() {
        let hvigor = r#"{ "modelVersion": "5.0.0" }"#;
        let package = r#"{ "modelVersion": "5.0.0" }"#;
        let facts = config_facts([
            ConfigFactDocument {
                context: HVIGOR_CONFIG_CONTEXT,
                text: hvigor,
            },
            ConfigFactDocument {
                context: OH_PACKAGE_CONTEXT,
                text: package,
            },
        ]);
        let parsed = parse(hvigor);
        let findings = super::findings(
            ConfigRole::ProjectHvigorConfig,
            &parsed,
            &facts,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        let equality = findings
            .iter()
            .find(|finding| finding.rule_id == "model-version-equality/1")
            .expect("the production relation rule applies");
        assert_eq!(equality.outcome.name(), "satisfied");
        assert_eq!(
            equality.counterpart,
            Some(FieldRef::new(OH_PACKAGE_CONTEXT, &["modelVersion"]))
        );

        // A disagreeing value is proven, and the range is the field's value.
        let package = r#"{ "modelVersion": "6.0.0" }"#;
        let mismatch = config_facts([
            ConfigFactDocument {
                context: HVIGOR_CONFIG_CONTEXT,
                text: hvigor,
            },
            ConfigFactDocument {
                context: OH_PACKAGE_CONTEXT,
                text: package,
            },
        ]);
        let findings = super::findings(
            ConfigRole::ProjectHvigorConfig,
            &parsed,
            &mismatch,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        let equality = findings
            .iter()
            .find(|finding| finding.rule_id == "model-version-equality/1")
            .expect("the production relation rule applies");
        assert!(equality.outcome.is_violation());
        let value = parsed
            .cst()
            .value_at_path(&["modelVersion".to_string()])
            .expect("the field exists");
        assert_eq!(equality.range, parsed.cst().node_range(value));

        // A missing operand is unknown; it is not a violation.
        let missing = config_facts([ConfigFactDocument {
            context: HVIGOR_CONFIG_CONTEXT,
            text: hvigor,
        }]);
        let findings = super::findings(
            ConfigRole::ProjectHvigorConfig,
            &parsed,
            &missing,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        let equality = findings
            .iter()
            .find(|finding| finding.rule_id == "model-version-equality/1")
            .expect("the production relation rule applies");
        assert_eq!(equality.outcome.name(), "unknown");
    }

    #[test]
    fn a_matrix_rule_without_sdk_facts_is_unknown_and_does_not_offer_values() {
        let text = r#"{ "compatibleSdkVersion": "5.0.0(41)", "compileSdkVersion": "5.0.0(42)" }"#;
        let parsed = parse(text);
        let facts = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text,
        }]);
        let findings = super::findings(
            ConfigRole::ProjectBuildProfile,
            &parsed,
            &facts,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        let matrix = findings
            .iter()
            .find(|finding| finding.rule_id == "hos-api-compatibility/1")
            .expect("the shipped matrix rule applies");
        assert_eq!(matrix.outcome.name(), "unknown");
        assert!(
            completion_values(
                matrix,
                matrix.range.start(),
                "",
                matrix.range.start(),
                &FrozenSdkFacts::new()
            )
            .is_none()
        );
    }

    #[test]
    fn a_published_row_offers_its_values_and_only_the_declared_resource_kind() {
        let text = r#"{ "compatibleSdkVersion": "5.0.0(41)", "compileSdkVersion": "5.0.0(42)" }"#;
        let parsed = parse(text);
        let facts = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text,
        }]);
        let mut sdk = sdk_with(Some(SdkComponent::Hms), Some(SdkApiLevel(42)));
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), sample_provenance());
        context.insert_minimum(
            HOS_API_COMPATIBILITY_ROW,
            SdkMinimumTable::new([(SdkApiLevel(42), SdkApiLevel(41))], sample_provenance()),
        );
        sdk.insert(BUILD_PROFILE_CONTEXT, context);
        let findings = super::findings(
            ConfigRole::ProjectBuildProfile,
            &parsed,
            &facts,
            &sdk,
            &RelationLimits::default(),
        );
        let matrix = findings
            .iter()
            .find(|finding| finding.rule_id == "hos-api-compatibility/1")
            .expect("the shipped matrix rule applies");
        assert_eq!(matrix.outcome.name(), "satisfied");

        let app = r#"{ "app": { "icon": "$media:icon" } }"#;
        let app_parsed = parse(app);
        let app_facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text: app,
        }]);
        let app_findings = super::findings(
            ConfigRole::AppManifest,
            &app_parsed,
            &app_facts,
            &sdk,
            &RelationLimits::default(),
        );
        let icon = app_findings
            .iter()
            .find(|finding| finding.rule_id == "app-icon-media/1")
            .expect("the resource rule applies");
        // A correct kind needs no replacement; the resource layer offers the
        // names of that kind at the reference-name segment.
        assert!(matches!(
            completion_values(
                icon,
                icon.range.start() + TextSize::from(2),
                "$media:icon",
                icon.range.start() + TextSize::from(1),
                &sdk
            ),
            Some(candidates) if candidates.values.is_empty()
        ));

        // A wrong kind at the type segment offers only the declared kind.
        let wrong_values = completion_values(
            icon,
            icon.range.start() + TextSize::from(2),
            "$string:icon",
            icon.range.start() + TextSize::from(1),
            &sdk,
        )
        .expect("the kind segment is claimed by the rule");
        assert_eq!(wrong_values.values.len(), 1);
        assert_eq!(wrong_values.values[0].0, "media");
    }

    #[test]
    fn completion_leaves_the_reference_name_to_the_resource_layer() {
        let text = r#"{ "app": { "icon": "$string:icon" } }"#;
        let parsed = parse(text);
        let facts = config_facts([ConfigFactDocument {
            context: APP_CONTEXT,
            text,
        }]);
        let sdk = FrozenSdkFacts::new();
        let findings = super::findings(
            ConfigRole::AppManifest,
            &parsed,
            &facts,
            &sdk,
            &RelationLimits::default(),
        );
        let icon = findings
            .iter()
            .find(|finding| finding.rule_id == "app-icon-media/1")
            .expect("the icon rule applies");
        let value_start = icon.range.start() + TextSize::from(1);
        let name_offset = value_start + TextSize::from("$string:ic".len() as u32);
        assert!(
            completion_values(icon, name_offset, "$string:icon", value_start, &sdk).is_none(),
            "the kind segment only is this rule's answer"
        );
    }

    #[test]
    fn a_matrix_candidate_replaces_the_whole_value() {
        let rule = SdkRuleDescriptor {
            id: "fixture-matrix/1",
            vocabulary: OVERLAY_VOCABULARY,
            role: ConfigRole::ProjectBuildProfile,
            component: ComponentGuard::Any,
            api_levels: ApiLevelWindow::any(),
            field: FieldRef::new(BUILD_PROFILE_CONTEXT, &["compileSdkVersion"]),
            allowed: SdkAllowedSource::MatrixRow("fixture.versions"),
            origin: super::super::overlay::RuleOrigin::Hapx {
                convention: "fixture-matrix",
            },
        };
        let text = r#"{ "compileSdkVersion": "41" }"#;
        let parsed = parse(text);
        let node = parsed
            .cst()
            .value_at_path(&["compileSdkVersion".to_string()])
            .expect("the value");
        let range = parsed.cst().node_range(node);
        let value_start = range.start() + TextSize::from(1);
        let finding = OverlayFinding {
            rule_id: rule.id,
            family: SemanticFamily::Sdk,
            role: ConfigRole::ProjectBuildProfile,
            field: rule.field,
            path: rule
                .field
                .path
                .iter()
                .map(|segment| (*segment).to_string())
                .collect(),
            origin: rule.origin,
            outcome: OverlayOutcome::Sdk(SdkOutcome::Unknown {
                reason: String::new(),
            }),
            provenances: Vec::new(),
            range,
            counterpart: None,
        };
        let mut sdk = FrozenSdkFacts::new();
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), sample_provenance());
        context.insert_matrix(
            "fixture.versions",
            SdkFactSet::new(["42", "43"], sample_provenance()),
        );
        sdk.insert(BUILD_PROFILE_CONTEXT, context);
        let candidates = completion_for_rule(&rule, &finding, value_start, "41", value_start, &sdk)
            .expect("the row is published");
        assert_eq!(candidates.values[0].0, "42");
        let start = usize::from(candidates.replace.start());
        let end = usize::from(candidates.replace.end());
        assert_eq!(&text[start..end], "41");
        let applied = format!(
            "{}{}{}",
            &text[..start],
            candidates.values[0].0,
            &text[end..]
        );
        assert_eq!(applied, r#"{ "compileSdkVersion": "42" }"#);
    }

    fn sample_provenance() -> SdkFactProvenance {
        SdkFactProvenance {
            file: "f".to_string(),
            method: "m".to_string(),
            version: "v".to_string(),
            sha256: "0".repeat(64),
        }
    }

    #[test]
    fn every_resource_kind_is_one_declaration_and_a_data_test() {
        // float/symbol/font have no shipped configuration field today; the
        // vocabulary and evaluator accept them as declarations, so a future
        // field is data only.
        for kind in [
            ResourceKind::Media,
            ResourceKind::Color,
            ResourceKind::String,
            ResourceKind::Float,
            ResourceKind::Symbol,
            ResourceKind::Font,
            ResourceKind::Profile,
        ] {
            let rule = SdkRuleDescriptor {
                id: "fixture-resource-kind/1",
                vocabulary: OVERLAY_VOCABULARY,
                role: ConfigRole::AppManifest,
                component: ComponentGuard::Any,
                api_levels: ApiLevelWindow::any(),
                field: FieldRef::new(APP_CONTEXT, &["app", "icon"]),
                allowed: SdkAllowedSource::ResourceType(kind),
                origin: super::super::overlay::RuleOrigin::Hapx {
                    convention: "fixture-resource-kind",
                },
            };
            let value = format!("${}:icon", kind.token());
            let mut facts = ConfigFacts::new();
            facts.insert(APP_CONTEXT, &["app", "icon"], FactValue::Text(value));
            let verdict = super::super::overlay::evaluate_sdk(
                &rule,
                ConfigRole::AppManifest,
                &facts,
                &FrozenSdkFacts::new(),
                &RelationLimits::default(),
            )
            .expect("a valid declaration");
            assert_eq!(verdict.outcome.name(), "satisfied", "{}", kind.token());
        }
    }

    #[test]
    fn a_minimum_table_over_budget_or_with_a_broken_citation_is_unknown() {
        let rule = &SDK_RULES[0];
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), sample_provenance());
        context.insert_minimum(
            HOS_API_COMPATIBILITY_ROW,
            SdkMinimumTable::new(
                (0..5).map(|level| (SdkApiLevel(level + 40), SdkApiLevel(40))),
                sample_provenance(),
            ),
        );
        let mut sdk = FrozenSdkFacts::new();
        sdk.insert(BUILD_PROFILE_CONTEXT, context);
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["compileSdkVersion"],
            FactValue::Text("12".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["compatibleSdkVersion"],
            FactValue::Text("9".to_string()),
        );
        let limits = RelationLimits {
            max_matrix_values: 2,
            ..RelationLimits::default()
        };
        assert!(
            super::super::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &sdk,
                &limits,
            )
            .expect("valid")
            .outcome
            .name()
                == "unknown"
        );

        // A citation that does not name its bytes is unknown, never a verdict.
        let mut context =
            SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(12), sample_provenance());
        context.insert_minimum(
            HOS_API_COMPATIBILITY_ROW,
            SdkMinimumTable::new(
                [(SdkApiLevel(42), SdkApiLevel(40))],
                SdkFactProvenance {
                    file: "f".to_string(),
                    method: "m".to_string(),
                    version: "v".to_string(),
                    sha256: "not-a-digest".to_string(),
                },
            ),
        );
        let mut broken = FrozenSdkFacts::new();
        broken.insert(BUILD_PROFILE_CONTEXT, context);
        assert!(
            super::super::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &broken,
                &RelationLimits::default(),
            )
            .expect("valid")
            .outcome
            .name()
                == "unknown"
        );
    }

    #[test]
    fn removing_a_fact_leaves_no_stale_verdict() {
        let hvigor = r#"{ "modelVersion": "5.0.0" }"#;
        let package = r#"{ "modelVersion": "5.0.0" }"#;
        let parsed = parse(hvigor);
        let with_package = config_facts([
            ConfigFactDocument {
                context: HVIGOR_CONFIG_CONTEXT,
                text: hvigor,
            },
            ConfigFactDocument {
                context: OH_PACKAGE_CONTEXT,
                text: package,
            },
        ]);
        let without_package = config_facts([ConfigFactDocument {
            context: HVIGOR_CONFIG_CONTEXT,
            text: hvigor,
        }]);
        let satisfied = super::findings(
            ConfigRole::ProjectHvigorConfig,
            &parsed,
            &with_package,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        let unknown = super::findings(
            ConfigRole::ProjectHvigorConfig,
            &parsed,
            &without_package,
            &FrozenSdkFacts::new(),
            &RelationLimits::default(),
        );
        assert!(
            satisfied
                .iter()
                .any(|finding| finding.outcome.name() == "satisfied")
        );
        assert!(
            unknown
                .iter()
                .all(|finding| finding.outcome.name() != "satisfied")
        );
    }

    #[test]
    fn the_query_view_reads_the_current_build_profile_and_falls_back_to_the_load() {
        let frozen = sdk_with(Some(SdkComponent::Hms), Some(SdkApiLevel(42)));
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["runtimeOS"],
            FactValue::Text("OpenHarmony".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["compileSdkVersion"],
            FactValue::Text("5.0.0(43)".to_string()),
        );
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &facts,
            current: None,
        };
        assert_eq!(
            view.component(BUILD_PROFILE_CONTEXT),
            Some(SdkComponent::OpenHarmony)
        );
        assert_eq!(view.api_level(BUILD_PROFILE_CONTEXT), Some(SdkApiLevel(43)));

        // A context the document does not describe answers from the load.
        assert_eq!(view.component("other"), None);
        assert_eq!(view.api_level("other"), None);
    }

    #[test]
    fn a_mixed_or_unknown_runtime_os_is_unknown_not_guessed() {
        let mixed = r#"{
        "app": { "products": [
            { "runtimeOS": "HarmonyOS" },
            { "runtimeOS": "OpenHarmony" }
        ] }
    }"#;
        assert_eq!(runtime_component(mixed), None);
        let unknown = r#"{ "runtimeOS": "Other" }"#;
        assert_eq!(runtime_component(unknown), None);
        let hms = r#"{ "runtimeOS": "HarmonyOS" }"#;
        assert_eq!(runtime_component(hms), Some(SdkComponent::Hms));
    }

    #[test]
    fn an_ambiguous_current_runtime_os_does_not_fall_back_to_the_load() {
        // Top-level and nested declarations disagree: the current document is
        // ambiguous, so the query view must not answer from the frozen Hms
        // component.
        let mut facts = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{
                "runtimeOS": "HarmonyOS",
                "app": { "products": [ { "runtimeOS": "OpenHarmony" } ] }
            }"#,
        }]);
        fill_canonical(&mut facts, RUNTIME_OS_PATH, Some("HarmonyOS"));
        let frozen = sdk_with(Some(SdkComponent::Hms), Some(SdkApiLevel(42)));
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &facts,
            current: None,
        };
        assert_eq!(view.component(BUILD_PROFILE_CONTEXT), None);
        assert!(
            view.unknown_reason(BUILD_PROFILE_CONTEXT, "component")
                .is_some_and(|reason| reason.contains("conflicting")),
            "the evaluator must be able to say why the component is unknown"
        );

        // The same rule applies when no top-level field exists: two nested
        // declarations disagree and the load component is not a tie-breaker.
        let mut nested = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{ "app": { "products": [
                { "runtimeOS": "HarmonyOS" },
                { "runtimeOS": "OpenHarmony" }
            ] } }"#,
        }]);
        fill_canonical(&mut nested, RUNTIME_OS_PATH, Some("HarmonyOS"));
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &nested,
            current: None,
        };
        assert_eq!(view.component(BUILD_PROFILE_CONTEXT), None);
    }

    #[test]
    fn the_query_view_cites_the_current_build_profile() {
        let frozen = sdk_with(Some(SdkComponent::Hms), Some(SdkApiLevel(42)));
        let current = sample_provenance();
        // Only one half comes from the current document: the mixed window has
        // no single citation, so it reports none rather than the current text.
        let mut only_runtime = ConfigFacts::new();
        only_runtime.insert(
            BUILD_PROFILE_CONTEXT,
            &["runtimeOS"],
            FactValue::Text("OpenHarmony".to_string()),
        );
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &only_runtime,
            current: Some(current.clone()),
        };
        assert_eq!(
            view.component(BUILD_PROFILE_CONTEXT),
            Some(SdkComponent::OpenHarmony)
        );
        assert_eq!(view.provenance(BUILD_PROFILE_CONTEXT), None);

        let mut both = ConfigFacts::new();
        both.insert(
            BUILD_PROFILE_CONTEXT,
            &["runtimeOS"],
            FactValue::Text("HarmonyOS".to_string()),
        );
        both.insert(
            BUILD_PROFILE_CONTEXT,
            &["compileSdkVersion"],
            FactValue::Text("5.0.0(42)".to_string()),
        );
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &both,
            current: Some(current.clone()),
        };
        assert_eq!(view.provenance(BUILD_PROFILE_CONTEXT), Some(current));

        // No document fields: the load owns both halves, so the load citation
        // is the honest one.
        let view = QuerySdkFacts {
            frozen: &frozen,
            config: &ConfigFacts::new(),
            current: Some(sample_provenance()),
        };
        assert_eq!(
            view.provenance(BUILD_PROFILE_CONTEXT),
            frozen.provenance(BUILD_PROFILE_CONTEXT)
        );
    }

    #[test]
    fn the_sdk_facts_digest_moves_with_the_matrix_and_its_citation() {
        let provenance = |sha: char| SdkFactProvenance {
            file: "f".to_string(),
            method: "m".to_string(),
            version: "v".to_string(),
            sha256: sha.to_string().repeat(64),
        };
        // The context citation is deliberately constant: only the row/table
        // citation below changes, so a digest difference proves the row/table
        // provenance itself is hashed (the context half is covered separately).
        let matrix = |sha: char| {
            let mut context =
                SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), provenance('0'));
            context.insert_matrix("fixture.row", SdkFactSet::new(["42"], provenance(sha)));
            let mut facts = FrozenSdkFacts::new();
            facts.insert(BUILD_PROFILE_CONTEXT, context);
            facts
        };
        let minimum = |sha: char| {
            let mut context =
                SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), provenance('0'));
            context.insert_minimum(
                HOS_API_COMPATIBILITY_ROW,
                SdkMinimumTable::new([(SdkApiLevel(42), SdkApiLevel(41))], provenance(sha)),
            );
            let mut facts = FrozenSdkFacts::new();
            facts.insert(BUILD_PROFILE_CONTEXT, context);
            facts
        };
        let threshold = |sha: char, level: u32| {
            let mut context =
                SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), provenance('0'));
            context.insert_threshold(
                FA_STAGE_MINIMUM_ROW,
                SdkThresholdTable::new([("faMode", SdkApiLevel(level))], provenance(sha)),
            );
            let mut facts = FrozenSdkFacts::new();
            facts.insert(BUILD_PROFILE_CONTEXT, context);
            facts
        };
        let empty = || {
            let mut facts = FrozenSdkFacts::new();
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                SdkContextFacts::new(SdkComponent::Hms, SdkApiLevel(42), provenance('0')),
            );
            facts
        };
        // Adding a row moves the digest even with one citation.
        assert_ne!(sdk_facts_digest(&empty()), sdk_facts_digest(&matrix('0')));
        assert_ne!(sdk_facts_digest(&empty()), sdk_facts_digest(&minimum('0')));
        // Same entries and the same context citation; only the row/table
        // citation changes. The digest must move for both matrix kinds.
        assert_ne!(
            sdk_facts_digest(&matrix('0')),
            sdk_facts_digest(&matrix('1'))
        );
        assert_ne!(
            sdk_facts_digest(&minimum('0')),
            sdk_facts_digest(&minimum('1'))
        );
        // A conditional-minimum row is a fact: its entries and its citation
        // both move the digest, even when the context citation and the
        // API-level matrix are unchanged.
        assert_ne!(
            sdk_facts_digest(&empty()),
            sdk_facts_digest(&threshold('0', 8))
        );
        assert_ne!(
            sdk_facts_digest(&threshold('0', 8)),
            sdk_facts_digest(&threshold('0', 9))
        );
        assert_ne!(
            sdk_facts_digest(&threshold('0', 8)),
            sdk_facts_digest(&threshold('1', 8))
        );
        // The device-type classification is a vendor fact too: editing its
        // members or its citation moves the digest.
        let classification = |values: &[&str], sha: char| {
            let mut context = SdkContextFacts::unpublished(None);
            context.insert_classification(
                RICH_DEVICE_TYPES_ROW,
                SdkFactSet::new(values.iter().copied(), provenance(sha)),
            );
            let mut facts = FrozenSdkFacts::new();
            facts.insert(DEVICE_CLASS_CONTEXT, context);
            facts
        };
        assert_ne!(
            sdk_facts_digest(&empty()),
            sdk_facts_digest(&classification(&["phone"], '0'))
        );
        assert_ne!(
            sdk_facts_digest(&classification(&["phone"], '0')),
            sdk_facts_digest(&classification(&["phone", "tablet"], '0'))
        );
        assert_ne!(
            sdk_facts_digest(&classification(&["phone"], '0')),
            sdk_facts_digest(&classification(&["phone"], '1'))
        );
    }

    fn shipped_rule(id: &str) -> &'static SdkRuleDescriptor {
        crate::config_lang::schema::overlay::SDK_RULES
            .iter()
            .find(|rule| rule.id == id)
            .unwrap_or_else(|| panic!("{id} is not a shipped SDK rule"))
    }

    fn provenance(file: &str, method: &str) -> SdkFactProvenance {
        SdkFactProvenance {
            file: file.to_string(),
            method: method.to_string(),
            version: "26.0.0.851".to_string(),
            sha256: "a".repeat(64),
        }
    }

    fn threshold_sdk(row: &str, entries: &[(&str, u32)]) -> FrozenSdkFacts {
        let mut context = SdkContextFacts::unpublished(None);
        context.component = Some(SdkComponent::Hms);
        context.api_level = Some(SdkApiLevel(42));
        context.insert_threshold(
            row,
            SdkThresholdTable::new(
                entries
                    .iter()
                    .map(|(branch, level)| (*branch, SdkApiLevel(*level))),
                provenance(VENDOR_VALIDATE_UTIL, VENDOR_API_COMPATIBLE_METHOD),
            ),
        );
        let mut facts = FrozenSdkFacts::new();
        facts.insert(BUILD_PROFILE_CONTEXT, context);
        facts
    }

    fn config_with(pairs: &[(&str, &str)]) -> ConfigFacts {
        let mut facts = ConfigFacts::new();
        for (name, value) in pairs {
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &[name],
                FactValue::Text((*value).to_string()),
            );
        }
        facts
    }

    #[test]
    fn the_conditional_minimum_parsers_read_only_their_own_vendor_branches() {
        let script = br#"static apiCompatibleCheck(e,i,t){if((null==t?void 0:t.getApiType())===hap_extra_info_js_1.ApiType.FA&&i.getCompatibleApiVersion()<=7)return{suggestedVersion:8,errorHandler:()=>{}};const o={suggestedVersion:-1};(null==t?void 0:t.getApiType())!==hap_extra_info_js_1.ApiType.STAGE&&!i.isHarmonyOS()||(null==t?void 0:t.getApiType())===hap_extra_info_js_1.ApiType.STAGE&&i.getCompatibleApiVersion()<=8)return{suggestedVersion:9,errorHandler:()=>{}};}"#;
        assert_eq!(
            extract_api_type_minimums(script),
            Some(vec![
                ("faMode".to_string(), SdkApiLevel(8)),
                ("stageMode".to_string(), SdkApiLevel(9)),
            ])
        );
        assert!(extract_api_type_minimums(b"nothing here").is_none());
        assert!(
            extract_api_type_minimums(b"ApiType.FA&&x)return{suggestedVersion:8}").is_none(),
            "the STAGE branch must publish too"
        );

        let constants = br#"exports.VersionConst=VersionConst,VersionConst.SUPPORT_COMPILE_VERSION=getHosCompileVersion(),VersionConst.MINIMUM_COMPATIBLE_VERSION="4.0.0(10)",VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION="4.1.0(11)",VersionConst.CURRENT_MODEL_VERSION="6.0.0";"#;
        assert_eq!(
            extract_compatible_minimums(constants),
            Some((SdkApiLevel(10), SdkApiLevel(11)))
        );
        assert!(
            extract_compatible_minimums(b"VersionConst.MINIMUM_COMPATIBLE_VERSION=\"4.0.0(10)\"")
                .is_none()
        );
        assert!(extract_compatible_minimums(b"").is_none());

        let model = br#"VersionConst.CURRENT_MODEL_VERSION=getCurrentModelVersion(),VersionConst.MINIMUM_MODEL_VERSION="5.0.0";"#;
        assert_eq!(
            extract_minimum_model_version(model),
            Some("5.0.0".to_string())
        );
        assert!(
            extract_minimum_model_version(b"VersionConst.MINIMUM_MODEL_VERSION=\"\"").is_none()
        );
        assert!(
            extract_minimum_model_version(b"VersionConst.MINIMUM_MODEL_VERSION=\"six\"").is_none(),
            "a non-version literal publishes nothing"
        );

        let package = br#"{"data":{"platformVersion":"26.0.0","apiVersion":"26"}}"#;
        assert_eq!(
            extract_sdk_package_versions(package),
            Some(("26.0.0".to_string(), "26".to_string()))
        );
        assert!(extract_sdk_package_versions(br#"{"data":{}}"#).is_none());
        assert_eq!(
            supported_compile_sdk("26.0.0", "26"),
            Some("26.0.0".to_string())
        );
        assert_eq!(
            supported_compile_sdk("5.0.0", "12"),
            Some("5.0.0(12)".to_string())
        );
        assert!(supported_compile_sdk("26.0.0", "not-a-level").is_none());
    }

    #[test]
    fn the_compatible_sdk_minimum_reads_the_atomic_service_branch() {
        let rule = shipped_rule("compatible-sdk-version-minimum/1");
        let limits = RelationLimits::default();
        let sdk = threshold_sdk(COMPATIBLE_MINIMUM_ROW, &[("false", 10), ("true", 11)]);

        for (atomic, version, expected) in [
            ("false", "9", "violated"),
            ("false", "10", "satisfied"),
            ("false", "11", "satisfied"),
            ("true", "10", "violated"),
            ("true", "11", "satisfied"),
        ] {
            let facts =
                config_with(&[("compatibleSdkVersion", version), ("atomicService", atomic)]);
            let verdict = crate::config_lang::schema::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &sdk,
                &limits,
            )
            .expect("a well-formed declaration");
            assert_eq!(verdict.outcome.name(), expected, "{atomic}/{version}");
            if expected == "violated" {
                assert!(verdict.outcome.is_violation());
                assert!(verdict.outcome.diagnostic_message().is_some());
            }
        }

        // A missing branch fact is unknown, not a violation.
        let facts = config_with(&[("compatibleSdkVersion", "9")]);
        let verdict = crate::config_lang::schema::overlay::evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &sdk,
            &limits,
        )
        .expect("a well-formed declaration");
        assert!(
            matches!(verdict.outcome, SdkOutcome::Unknown { .. }),
            "{verdict:?}"
        );
        // An OpenHarmony project is outside the vendor's `isHarmonyOS()` branch.
        let mut open_context = SdkContextFacts::unpublished(None);
        open_context.component = Some(SdkComponent::OpenHarmony);
        open_context.api_level = Some(SdkApiLevel(42));
        open_context.insert_threshold(
            COMPATIBLE_MINIMUM_ROW,
            SdkThresholdTable::new(
                [("false", SdkApiLevel(10)), ("true", SdkApiLevel(11))],
                provenance(VENDOR_VERSION_CONST, VENDOR_VERSION_CONST_METHOD),
            ),
        );
        let mut open_sdk = FrozenSdkFacts::new();
        open_sdk.insert(BUILD_PROFILE_CONTEXT, open_context);
        let facts = config_with(&[("compatibleSdkVersion", "9"), ("atomicService", "false")]);
        let verdict = crate::config_lang::schema::overlay::evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &open_sdk,
            &limits,
        )
        .expect("a well-formed declaration");
        assert!(matches!(verdict.outcome, SdkOutcome::NotApplicable { .. }));

        // A missing row is unknown too.
        let facts = config_with(&[("compatibleSdkVersion", "9"), ("atomicService", "false")]);
        let verdict = crate::config_lang::schema::overlay::evaluate_sdk(
            rule,
            ConfigRole::ProjectBuildProfile,
            &facts,
            &FrozenSdkFacts::new(),
            &limits,
        )
        .expect("a well-formed declaration");
        assert!(
            matches!(verdict.outcome, SdkOutcome::Unknown { reason } if reason.contains("not published"))
        );
    }

    #[test]
    fn the_fa_minimum_applies_only_to_the_fa_branch() {
        let rule = shipped_rule("fa-compatible-sdk-minimum/1");
        let limits = RelationLimits::default();
        let sdk = threshold_sdk(FA_STAGE_MINIMUM_ROW, &[("faMode", 8), ("stageMode", 9)]);
        let evaluate = |api_type: &str, version: &str| {
            let mut facts = ConfigFacts::new();
            facts.insert(
                "module-build-profile",
                &["apiType"],
                FactValue::Text(api_type.to_string()),
            );
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &["compatibleSdkVersion"],
                FactValue::Text(version.to_string()),
            );
            crate::config_lang::schema::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &sdk,
                &limits,
            )
            .expect("a well-formed declaration")
            .outcome
        };
        let below = evaluate("faMode", "7");
        assert_eq!(below.name(), "violated");
        assert!(below.is_violation());
        assert!(below.diagnostic_message().is_some());
        assert_eq!(evaluate("faMode", "8").name(), "satisfied");
        assert_eq!(evaluate("faMode", "9").name(), "satisfied");
        assert!(matches!(
            evaluate("stageMode", "7"),
            SdkOutcome::NotApplicable { .. }
        ));
        // An unpublished apiType never becomes a violation.
        let outcome = {
            let mut facts = ConfigFacts::new();
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &["compatibleSdkVersion"],
                FactValue::Text("7".to_string()),
            );
            crate::config_lang::schema::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &sdk,
                &limits,
            )
            .expect("a well-formed declaration")
            .outcome
        };
        assert!(matches!(outcome, SdkOutcome::Unknown { .. }), "{outcome:?}");
    }

    #[test]
    fn the_stage_minimum_applies_only_to_the_stage_branch() {
        let rule = shipped_rule("stage-compatible-sdk-minimum/1");
        let limits = RelationLimits::default();
        let sdk = threshold_sdk(FA_STAGE_MINIMUM_ROW, &[("faMode", 8), ("stageMode", 9)]);
        let evaluate = |api_type: &str, version: &str| {
            let mut facts = ConfigFacts::new();
            facts.insert(
                "module-build-profile",
                &["apiType"],
                FactValue::Text(api_type.to_string()),
            );
            facts.insert(
                BUILD_PROFILE_CONTEXT,
                &["compatibleSdkVersion"],
                FactValue::Text(version.to_string()),
            );
            crate::config_lang::schema::overlay::evaluate_sdk(
                rule,
                ConfigRole::ProjectBuildProfile,
                &facts,
                &sdk,
                &limits,
            )
            .expect("a well-formed declaration")
            .outcome
        };
        let below = evaluate("stageMode", "8");
        assert_eq!(below.name(), "violated");
        assert!(below.is_violation());
        assert!(below.diagnostic_message().is_some());
        assert_eq!(evaluate("stageMode", "9").name(), "satisfied");
        assert!(matches!(
            evaluate("faMode", "8"),
            SdkOutcome::NotApplicable { .. }
        ));
    }

    #[test]
    fn the_producer_publishes_both_threshold_rows_with_their_own_citations() {
        let mut inputs = Inputs::new();
        inputs.set_file(
            Path::new("/c/project/build-profile.json5"),
            Arc::<str>::from(BUILD_PROFILE),
            None,
            None,
        );
        let root = Path::new("/c/deveco/api-1.0-ide-26.0.0.851");
        let mut reader = crate::config_lang::schema::MemSchemaReader::new();
        reader.insert(
            root.join(VENDOR_VALIDATE_UTIL),
            br#"ValidateUtil.hosApiCompatible=new Map([[42,41]]);class X{static apiCompatibleCheck(e,i,t){if((null==t?void 0:t.getApiType())===ApiType.FA&&i.getCompatibleApiVersion()<=7)return{suggestedVersion:8};if((null==t?void 0:t.getApiType())===ApiType.STAGE&&i.getCompatibleApiVersion()<=8)return{suggestedVersion:9};}}ValidateUtil.richDeviceTypes=new Set(["phone"]);ValidateUtil.liteDeviceTypes=new Set(["router"]);"#.to_vec(),
        );
        reader.insert(
            root.join(VENDOR_VERSION_CONST),
            br#"VersionConst.MINIMUM_COMPATIBLE_VERSION="4.0.0(10)",VersionConst.ATOMIC_SERVICE_MINIMUM_COMPATIBLE_VERSION="4.1.0(11)",VersionConst.MINIMUM_MODEL_VERSION="5.0.0";"#.to_vec(),
        );
        reader.insert(
            root.join(SDK_PACKAGE_JSON),
            br#"{"data":{"platformVersion":"26.0.0","apiVersion":"26"}}"#.to_vec(),
        );
        let build = build_sdk_facts(&project(), &inputs, &reader, Some(root));
        let api = build
            .facts
            .threshold(BUILD_PROFILE_CONTEXT, FA_STAGE_MINIMUM_ROW)
            .expect("the FA/Stage row is published");
        assert_eq!(api.minimum_for("faMode"), Some(SdkApiLevel(8)));
        assert_eq!(api.minimum_for("stageMode"), Some(SdkApiLevel(9)));
        assert_eq!(api.provenance.file, VENDOR_VALIDATE_UTIL);
        let compatible = build
            .facts
            .threshold(BUILD_PROFILE_CONTEXT, COMPATIBLE_MINIMUM_ROW)
            .expect("the compatible minimum row is published");
        assert_eq!(compatible.minimum_for("false"), Some(SdkApiLevel(10)));
        assert_eq!(compatible.minimum_for("true"), Some(SdkApiLevel(11)));
        assert_eq!(compatible.provenance.file, VENDOR_VERSION_CONST);
        assert_eq!(
            build
                .model_version_window
                .as_ref()
                .map(|window| window.text()),
            Some("5.0.0,26.0.0".to_string())
        );
        assert!(build.warnings.is_empty(), "{:?}", build.warnings);
    }

    #[test]
    fn the_atomic_service_fact_reads_the_target_product_and_app_fallback() {
        // The target/default product's bundleType wins.
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "name"],
            FactValue::Text("default".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "bundleType"],
            FactValue::Text("atomicService".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "1", "name"],
            FactValue::Text("other".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "1", "bundleType"],
            FactValue::Text("app".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert_eq!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Text("true".to_string()),
            "the default product answers, not the sibling"
        );

        // A project with products but no default product has no target.
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "name"],
            FactValue::Text("other".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "bundleType"],
            FactValue::Text("atomicService".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert!(matches!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Unknown(_)
        ));

        // The app manifest is the vendor's fallback when the target names none.
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "name"],
            FactValue::Text("default".to_string()),
        );
        facts.insert(
            APP_CONTEXT,
            &["app", "bundleType"],
            FactValue::Text("atomicService".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert_eq!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Text("true".to_string())
        );

        // A parsed app manifest that omits the field is the vendor default,
        // "app", not an unknown fact.
        let mut facts = ConfigFacts::new();
        facts.insert(
            APP_CONTEXT,
            &["app", "bundleName"],
            FactValue::Text("com.example".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert_eq!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Text("false".to_string())
        );

        // An invalid app value is unknown, never a guessed branch.
        let mut facts = ConfigFacts::new();
        facts.insert(
            APP_CONTEXT,
            &["app", "bundleType"],
            FactValue::Text("bogus".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert!(matches!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Unknown(_)
        ));

        // A non-string product value is flattened as text and rejected too.
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "name"],
            FactValue::Text("default".to_string()),
        );
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["app", "products", "0", "bundleType"],
            FactValue::Text("42".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert!(matches!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Unknown(_)
        ));

        // The same value through the real JSON flattening path: a numeric
        // bundleType is evidence of the wrong shape, not a valid branch.
        let mut facts = config_facts([ConfigFactDocument {
            context: BUILD_PROFILE_CONTEXT,
            text: r#"{ "app": { "products": [ { "name": "default", "bundleType": 42 } ] } }"#,
        }]);
        fill_atomic_service(&mut facts);
        assert!(matches!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Unknown(_)
        ));

        // Neither document was published: there is no branch to answer from.
        let mut facts = ConfigFacts::new();
        facts.insert(
            BUILD_PROFILE_CONTEXT,
            &["compileSdkVersion"],
            FactValue::Text("12".to_string()),
        );
        fill_atomic_service(&mut facts);
        assert!(matches!(
            facts.value(&FieldRef::new(BUILD_PROFILE_CONTEXT, &["atomicService"])),
            FactValue::Unknown(_)
        ));
    }
}
