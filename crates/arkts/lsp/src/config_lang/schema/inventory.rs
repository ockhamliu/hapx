//! The vendor **non-Schema** rule inventory.
//!
//! # Why an inventory at all
//!
//! The adapter's [`SchemaIdentity`](super::SchemaIdentity) answers "which bytes
//! did this role's Schema come from". It does not answer "which engineering
//! rules does this installation enforce that a JSON Schema cannot express" —
//! `validate-util.js` runs model-version checks, SDK compatibility checks and
//! local-dependency checks on top of the Schema, and the IDE has inspection
//! rules of its own. Treating full Schema-field coverage as full vendor-rule
//! coverage is the exact mistake this inventory exists to prevent.
//!
//! Every entry therefore records the *rule's own* provenance — the vendor file,
//! method, build and the SHA-256 of the bytes it was read from — plus the
//! configuration fields and context it inspects, the load phase, whether the
//! vendor Schema already states it, how hapx can express it (static Schema,
//! `relation`/`sdk`/`path` overlay, or not at all), the diagnostic token it
//! raises, and — for a rule hapx actually expresses — the tests that bind it. A
//! rule hapx does not express is recorded as a gap, counted by
//! [`uncovered_rules`], and never given a test name it does not have. The
//! scanning scope is stated in
//! [`SURVEYED_FILES`], and every file that was **not** read is named in
//! [`UNINVESTIGATED_FILES`] rather than silently omitted.
//!
//! # The digests are real, and they are not derived from this repository
//!
//! Each digest below was measured on the bytes of a DevEco Studio
//! [`INVENTORY_IDE_VERSION`] installation. Nothing here copies or redistributes
//! those bytes: the inventory is a citation, and a build that moves or changes a
//! file must fail its recorded SHA-256 instead of answering from different
//! rules. [`the_inventory_is_pinned_and_every_rule_is_bound`] pins the counts so
//! a new rule cannot be added without a test, a diagnostic and a surveyed file.
//!
//! # What this is not
//!
//! * It is not a second Schema. `in_schema` only says the vendor Schema already
//!   states the constraint; the Schema-side obligation count stays in
//!   `tests/configuration/field_matrix.rs`.
//! * It is not an executable rule. A natural-language vendor description is
//!   never a rule here; an entry must name the method and the diagnostic token
//!   the vendor actually emits.
//! * It does not claim the surveyed files are all of the vendor's rules. The
//!   uninvestigated list is part of the contract.

/// The IDE build every digest below was measured against.
pub const INVENTORY_IDE_VERSION: &str = "26.0.0.851";

/// One vendor file the inventory was read from, with its recorded identity.
///
/// `surface` says what the file is, so a reader can tell a bundled JS validator
/// from a Schema the adapter already loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurveyedFile {
    /// Path relative to the DevEco Studio `Contents` directory.
    pub path: &'static str,
    /// The IDE build this copy of the file was measured from. The same path may
    /// be surveyed for several builds; `(path, version)` is the key.
    pub version: &'static str,
    pub surface: VendorSurface,
    /// The SHA-256 measured on this build's bytes, lowercase hex.
    pub sha256: &'static str,
}

/// What kind of vendor artefact a surveyed file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorSurface {
    /// A bundled hvigor/orchestration JavaScript validator.
    HvigorScript,
    /// A JSON Schema the adapter loads for a role.
    Schema,
    /// A resource document the validator reads (not itself a Schema).
    ResourceFile,
}

/// The phase in which a vendor rule runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulePhase {
    /// A hvigor build/task validation (`validate-util.js`).
    Build,
    /// Startup-task processing at load (`process-startup-config.js`).
    Startup,
    /// An IDE inspection or contributor, where it has been surveyed.
    Ide,
}

impl RulePhase {
    pub const fn name(self) -> &'static str {
        match self {
            RulePhase::Build => "build",
            RulePhase::Startup => "startup",
            RulePhase::Ide => "ide",
        }
    }
}

/// How hapx can express a vendor rule, or why it cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expressibility {
    /// A standard JSON Schema keyword (`if`/`then`, `required`, `enum`,
    /// `pattern`, …) states it exactly.
    StaticSchema,
    /// The `relation` overlay family states it (cross-document equality, a
    /// version window a fact publishes).
    Relation,
    /// The `sdk` overlay family states it (a component/API-level window or a
    /// published matrix row).
    Sdk,
    /// The `path` overlay family states it (base/target/scheme and a frozen
    /// target universe).
    Path,
    /// The `collection` family states it: a whole-array partition, a per-element
    /// membership or a cross-member cardinality.
    Collection,
    /// No current layer states it, with the reason. "Not expressible today" is
    /// a recorded gap, not a silent pass.
    NotExpressible { reason: &'static str },
}

impl Expressibility {
    /// The overlay family token this rule maps to, when it maps to one.
    pub const fn family_token(self) -> Option<&'static str> {
        match self {
            Expressibility::Relation => Some("relation"),
            Expressibility::Sdk => Some("sdk"),
            Expressibility::Path => Some("path"),
            Expressibility::Collection => Some("collection"),
            Expressibility::StaticSchema | Expressibility::NotExpressible { .. } => None,
        }
    }

    /// A stable token for the ledger line.
    pub const fn name(self) -> &'static str {
        match self {
            Expressibility::StaticSchema => "static-schema",
            Expressibility::Relation => "overlay-relation",
            Expressibility::Sdk => "overlay-sdk",
            Expressibility::Path => "overlay-path",
            Expressibility::Collection => "overlay-collection",
            Expressibility::NotExpressible { .. } => "not-expressible",
        }
    }
}

/// One vendor rule that is not a plain Schema field constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorRule {
    /// A stable id, unique among the inventory.
    pub id: &'static str,
    /// The surveyed file the rule was read from; must match a [`SurveyedFile`]
    /// at [`Self::version`].
    pub file: &'static str,
    /// The IDE build the rule was transcribed from.
    pub version: &'static str,
    /// The vendor method or function that enforces it.
    pub method: &'static str,
    /// The configuration fields the rule reads, as dotted paths.
    pub fields: &'static [&'static str],
    /// The configuration context the fields live in.
    pub context: &'static str,
    pub phase: RulePhase,
    /// Whether the vendor Schema already states this rule (or part of it).
    pub in_schema: bool,
    /// For a rule the `path` family expresses, the declared field id it binds
    /// to (`PATH_FAMILY.field(selector)`). `None` everywhere else: a rule that
    /// names a path field must name the one selector that makes it real.
    pub selector: Option<&'static str>,
    pub expressibility: Expressibility,
    /// The vendor's own diagnostic token, when the rule reports one.
    pub diagnostic: Option<&'static str>,
    /// The tests that bind the rule. A rule the `relation`/`sdk`/`path` family
    /// (or the vendor Schema) expresses must name at least one that really
    /// exists; a recorded gap leaves this empty.
    pub tests: &'static [&'static str],
}

/// The files the inventory was actually read from.
pub const SURVEYED_FILES: &[SurveyedFile] = &[
    SurveyedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::HvigorScript,
        sha256: "5199f6b71f6938320df8ce435bd47e8dc5defb902bd3c3ad4cc0c701f7a64b0b",
    },
    SurveyedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/src/const/version-const.js",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::HvigorScript,
        sha256: "b782cfa8f1487964af27085e3f10c20717b20cb712a1e5baff0941fb57951b33",
    },
    SurveyedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::HvigorScript,
        sha256: "a37dc15cdadd81a160b1ec4c975a7be2c602e7aca27ed1f0ad986e41b798feb2",
    },
    SurveyedFile {
        path: "sdk/default/hms/toolchains/modulecheck/module.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "85ac44d502cf190f8e9999c56c1df98f09e8b2e77df8ecac5a5ca0e63281cfce",
    },
    SurveyedFile {
        path: "sdk/default/hms/toolchains/modulecheck/app.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "f1b367e07231cfb616b05a097f57ab78bd7206d7ac91ef05747ef550e552b848",
    },
    SurveyedFile {
        path: "sdk/default/openharmony/toolchains/modulecheck/pages.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "58fbc36ae9a1401fb5ab7a18f504ebbd5eb564cb9b6927f659d53de7b8c69a91",
    },
    SurveyedFile {
        path: "sdk/default/hms/toolchains/modulecheck/backup_config.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "fdc31ca9b0841fb9e2dc8c04504db008e9258626b5317310aba7807e588d326d",
    },
    SurveyedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/res/schemas/ohos-project-build-profile-schema.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "43a7c026e12ba7e98b7058dd9fb3854f1a69b3b7d085be59a70b725148971e04",
    },
    SurveyedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/res/schemas/ohos-module-build-profile-schema.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "138c0c14b2869a107744b29d26092bd349ace85669141bf08a0fbe3b18c9e20d",
    },
    SurveyedFile {
        path: "tools/ohpm/resources/schemas/oh-package-json5-schema-project.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "53116bba579fed05b376522de47cf8d73940834129cae1ef9224eac8ac96e8f1",
    },
    SurveyedFile {
        path: "tools/ohpm/resources/schemas/oh-package-json5-schema.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "711e0887f8ae29687796d3020d9ba587d5207a2e528bf9100b42405f65ab3ba3",
    },
    SurveyedFile {
        path: "tools/hvigor/hvigor/res/hvigor-config-schema.json",
        version: INVENTORY_IDE_VERSION,
        surface: VendorSurface::Schema,
        sha256: "e3ec1f04678c5f67d914105634c2e01f89e73e0015e14c5144fd4f075582a018",
    },
];

/// Files a reader might expect in the inventory but that were **not** read.
///
/// Naming them is the difference between "we surveyed the rules" and "we
/// surveyed some rules". Every entry is a follow-up, not a claim of coverage.
pub const UNINVESTIGATED_FILES: &[UninvestigatedFile] = &[
    UninvestigatedFile {
        path: "tools/hvigor/hvigor/src/base/util/validate-util.js",
        reason: "a second, differently-scoped validate-util.js (the hvigor core copy); \
                 the plugin copy is the one the build actually runs, but the core copy \
                 may carry additional checks",
    },
    UninvestigatedFile {
        path: "sdk/default/openharmony/toolchains/modulecheck/app.json",
        reason: "the openharmony sibling of the surveyed hms app schema; the adapter \
                 chooses hms and records the choice, but a per-component survey is not done",
    },
    UninvestigatedFile {
        path: "sdk/default/openharmony/toolchains/modulecheck/module.json",
        reason: "the openharmony sibling of the surveyed hms module schema; the \
                 extensionAbilities enum difference is recorded as an amendment, not surveyed",
    },
    UninvestigatedFile {
        path: "plugins/openharmony/lib/ohos-resource-26.0.0.851.jar!/com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
        reason: "the code-linter Schema is loaded by the adapter, but the linter's own \
                 rule implementations (not Schema keywords) were not enumerated",
    },
    UninvestigatedFile {
        path: "plugins/openharmony/lib/ohos-resource-26.0.0.851.jar!/com/huawei/deveco/res/ohos/json/schema/elementResourceSchema.json",
        reason: "resource identity is exercised by hapx's resource layer, but the \
                 IDE's additional resource inspections were not enumerated",
    },
    UninvestigatedFile {
        path: "plugins/openharmony/lib (IDE inspection classes)",
        reason: "Java/Kotlin inspection bytecode; a textual inventory cannot read it and \
                 no provider list was surveyed in this batch",
    },
    UninvestigatedFile {
        path: "tools/hvigor/hvigor-ohos-plugin/src/tasks (other tasks)",
        reason: "process-startup-config.js is the only task surveyed; other task-level \
                 checks are not enumerated",
    },
];

/// One file that was deliberately left out of [`SURVEYED_FILES`], with why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UninvestigatedFile {
    pub path: &'static str,
    pub reason: &'static str,
}

/// The surveyed vendor rules. Every entry cites a [`SURVEYED_FILES`] digest and
/// at least one test.
pub const INVENTORY: &[VendorRule] = &[
    VendorRule {
        id: "model-version-equality",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.modelVersionCheck",
        fields: &["hvigor-config.modelVersion", "oh-package.modelVersion"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Relation,
        diagnostic: Some("INCONSISTENT_MODEL_VERSION"),
        tests: &[
            "config_lang::schema::overlay::tests::equality_is_satisfied_only_when_both_contexts_hold_the_same_text",
            "config_lang::schema::overlay::tests::a_provenly_absent_operand_is_a_violation",
        ],
    },
    VendorRule {
        id: "model-version-supported",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.modelVersionCheck",
        fields: &["hvigor-config.modelVersion", "oh-package.modelVersion"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Relation,
        diagnostic: Some("UNSUPPORTED_MODEL_VERSION_OF_HVIGOR"),
        tests: &[
            "config_lang::schema::overlay::tests::a_version_inside_the_published_window_is_satisfied",
            "config_lang::schema::overlay::tests::a_version_below_the_lower_bound_is_a_violation",
            "config_lang::schema::overlay::tests::the_model_version_window_rule_binds_to_its_own_field",
        ],
    },
    VendorRule {
        id: "compile-sdk-version-supported",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.integrationVersionCheck",
        fields: &["build-profile.compileSdkVersion"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Sdk,
        diagnostic: Some("UNSUPPORTED_COMPILESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay::tests::the_compile_sdk_membership_rule_binds_to_its_own_field",
        ],
    },
    VendorRule {
        id: "compatible-sdk-version-minimum",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.integrationVersionCheck",
        fields: &[
            "build-profile.compatibleSdkVersion",
            "build-profile.bundleType",
        ],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Sdk,
        diagnostic: Some("UNSUPPORTED_COMPATIBLESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay_facts::tests::the_compatible_sdk_minimum_reads_the_atomic_service_branch",
            "config_lang::schema::overlay_facts::tests::the_atomic_service_fact_reads_the_target_product_and_app_fallback",
        ],
    },
    VendorRule {
        id: "openharmony-requires-compile-sdk",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.integrationVersionCheck",
        fields: &["build-profile.compileSdkVersion", "build-profile.runtimeOS"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::StaticSchema,
        diagnostic: Some("OPENHARMONY_WITHOUT_COMPILESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay::tests::standard_openharmony_compile_sdk_rule_fires_only_for_openharmony",
        ],
    },
    VendorRule {
        id: "compatible-sdk-version-required",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.apiConfigurationCheck",
        fields: &["build-profile.compatibleSdkVersion"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: true,
        selector: None,
        expressibility: Expressibility::StaticSchema,
        diagnostic: Some("NO_COMPATIBLESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay::tests::standard_compatible_sdk_required_rule_binds_to_the_product",
        ],
    },
    VendorRule {
        id: "openharmony-requires-compile-sdk-field",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.apiConfigurationCheck",
        fields: &["build-profile.compileSdkVersion", "build-profile.runtimeOS"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::StaticSchema,
        diagnostic: Some("NO_COMPILESDKVERSION_IN_OPENHARMONY"),
        tests: &[
            "config_lang::schema::overlay::tests::standard_numeric_compatible_also_requires_compile_sdk",
        ],
    },
    VendorRule {
        id: "fa-compatible-sdk-minimum",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.apiCompatibleCheck",
        fields: &[
            "build-profile.compatibleSdkVersion",
            "module-build-profile.apiType",
        ],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Sdk,
        diagnostic: Some("FA_COMPATIBLESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay_facts::tests::the_fa_minimum_applies_only_to_the_fa_branch",
        ],
    },
    VendorRule {
        id: "stage-compatible-sdk-minimum",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.apiCompatibleCheck",
        fields: &[
            "build-profile.compatibleSdkVersion",
            "module-build-profile.apiType",
        ],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Sdk,
        diagnostic: Some("STAGE_COMPATIBLESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay_facts::tests::the_stage_minimum_applies_only_to_the_stage_branch",
        ],
    },
    VendorRule {
        id: "hos-api-compatibility-matrix",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.hosApiMatrixCheck",
        fields: &[
            "build-profile.compileSdkVersion",
            "build-profile.compatibleSdkVersion",
        ],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Sdk,
        diagnostic: Some("API_COMPATIBLESDKVERSION"),
        tests: &[
            "config_lang::schema::overlay::tests::the_shipped_sdk_rule_is_a_declaration_that_never_invents_its_matrix",
            "config_lang::schema::overlay::tests::the_shipped_sdk_rule_cites_the_surveyed_vendor_bytes",
            "config_lang::schema::overlay::tests::the_hos_api_matrix_rule_binds_to_its_own_field",
        ],
    },
    VendorRule {
        id: "local-dependency-inside-module",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateLocalDependency",
        fields: &[
            "oh-package.dependencies[name]",
            "oh-package.devDependencies[name]",
            "module-build-profile.buildOption.strictMode.harLocalDependencyCheck",
        ],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: Some("file-dependency"),
        expressibility: Expressibility::Path,
        diagnostic: Some("THE_LOCAL_DEPENDENCY_BELOW_IN_MODULE_%S_IS_INVALID"),
        tests: &["config_lang::paths::tests::a_local_dependency_must_stay_inside_its_module"],
    },
    VendorRule {
        id: "target-customize-resource-path",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateTargetCustomizeResources",
        fields: &["module-build-profile.targets[].resource.directories[]"],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: Some("target-resource-dir"),
        expressibility: Expressibility::Path,
        diagnostic: Some("INVALID_TARGETS_RESOURCE"),
        tests: &[
            "config_lang::paths::tests::a_target_resource_directory_must_be_spelled_and_exist",
        ],
    },
    VendorRule {
        id: "hybrid-device-types",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateHybridDeviceTypes",
        fields: &["module.deviceTypes"],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Collection,
        diagnostic: Some("INCONSISTENT_DEVICE_TYPES"),
        tests: &[
            "config_lang::schema::collection::tests::a_rich_and_lite_mix_is_the_only_hybrid_violation",
        ],
    },
    VendorRule {
        id: "mini-system-device-types-unequal",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateHybridDeviceTypes",
        fields: &["module.deviceTypes"],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Collection,
        diagnostic: Some("UNEQUAL_MINI_SYSTEM_DEVICE_TYPES"),
        tests: &["config_lang::schema::collection::tests::an_all_lite_collection_is_capped_at_one"],
    },
    VendorRule {
        id: "fa-lite-device-types",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateFALiteDevice",
        fields: &[
            "fa-config.module.deviceType",
            "module-build-profile.apiType",
        ],
        context: "fa-config",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Collection,
        diagnostic: Some("FA_MINI_SYSTEM_DEVICE_TYPES"),
        tests: &[
            "config_lang::schema::collection::tests::the_fa_legacy_device_type_is_the_collection_the_rule_reads",
            "config_lang::schema::collection::tests::the_fa_check_is_not_applicable_on_stage",
        ],
    },
    VendorRule {
        // Expressible with standard JSON Schema keywords:
        // `contains` + `properties.name.const: "default"` on
        // `products` states it exactly, and the evaluator supports
        // `contains` (`schema/evaluate.rs`). No shipped Schema carries that
        // clause yet, so the rule stays an uncovered gap below.
        id: "default-product-required",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateContainsDefault",
        fields: &["build-profile.app.products[].name"],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::StaticSchema,
        diagnostic: Some("NO_DEFAULT_PRODUCT"),
        tests: &[
            "config_lang::schema::overlay::tests::standard_default_product_rule_covers_empty_and_named_products",
        ],
    },
    VendorRule {
        id: "unique-module-and-product-names",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.validateDuplicatedName",
        fields: &[
            "build-profile.modules[].name",
            "build-profile.app.products[].name",
        ],
        context: "project",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Collection,
        diagnostic: Some("UNEQUAL_NAMES"),
        tests: &[
            "config_lang::schema::collection::tests::module_names_are_compared_case_insensitively_and_products_exactly",
        ],
    },
    VendorRule {
        id: "single-default-card",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.isDefaultCheck",
        fields: &["form-config.forms[].isDefault"],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::Collection,
        diagnostic: Some("ONLY_DEFAULT_CARD"),
        tests: &[
            "config_lang::schema::collection::tests::at_most_one_default_card_counts_only_true",
        ],
    },
    VendorRule {
        id: "update-enabled-fields",
        file: "tools/hvigor/hvigor-ohos-plugin/src/utils/validate/validate-util.js",
        version: INVENTORY_IDE_VERSION,
        method: "ValidateUtil.checkUpdateEnable",
        fields: &[
            "module.formConfig.forms[].updateEnabled",
            "module.formConfig.forms[].scheduledUpdateTime",
            "module.formConfig.forms[].updateDuration",
        ],
        context: "module",
        phase: RulePhase::Build,
        in_schema: false,
        selector: None,
        expressibility: Expressibility::StaticSchema,
        diagnostic: Some(
            "WHEN_UPDATEENABLED_EXISTS_UPDATEDURATION_AND_SCHEDULEUPDATETIME_ARE_NOT_EMPTY",
        ),
        tests: &[
            "config_lang::schema::overlay::tests::standard_update_enabled_rule_covers_both_fields_and_missing",
        ],
    },
    VendorRule {
        id: "startup-src-entry-absolute",
        file: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        method: "ProcessStartupConfig.checkStartupPath",
        fields: &[
            "startup-profile.startupTasks[].srcEntry",
            "startup-profile.configEntry",
        ],
        context: "module",
        phase: RulePhase::Startup,
        in_schema: false,
        selector: Some("startup-src-entry"),
        expressibility: Expressibility::Path,
        diagnostic: Some("STARTUP_SRCENTRY_IS_ABSOLUTE"),
        tests: &["config_lang::paths::tests::a_startup_entry_must_not_be_absolute"],
    },
    VendorRule {
        id: "startup-src-entry-suffix",
        file: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        method: "ProcessStartupConfig.checkStartupPath",
        fields: &[
            "startup-profile.startupTasks[].srcEntry",
            "startup-profile.configEntry",
        ],
        context: "module",
        phase: RulePhase::Startup,
        in_schema: false,
        selector: Some("startup-src-entry"),
        expressibility: Expressibility::Path,
        diagnostic: Some("STARTUP_SRCENTRY_SUFFIX"),
        tests: &["config_lang::paths::tests::a_startup_entry_must_end_in_an_accepted_extension"],
    },
    VendorRule {
        id: "startup-src-entry-inside-module",
        file: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        method: "ProcessStartupConfig.checkStartupPath",
        fields: &[
            "startup-profile.startupTasks[].srcEntry",
            "startup-profile.configEntry",
        ],
        context: "module",
        phase: RulePhase::Startup,
        in_schema: false,
        selector: Some("startup-src-entry"),
        expressibility: Expressibility::Path,
        diagnostic: Some("STARTUP_SRCENTRY_MODULE_FILE"),
        tests: &["config_lang::paths::tests::a_startup_entry_must_stay_inside_the_module"],
    },
    VendorRule {
        id: "startup-src-entry-exists",
        file: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        method: "ProcessStartupConfig.checkStartupPath",
        fields: &[
            "startup-profile.startupTasks[].srcEntry",
            "startup-profile.configEntry",
        ],
        context: "module",
        phase: RulePhase::Startup,
        in_schema: false,
        selector: Some("startup-src-entry"),
        expressibility: Expressibility::Path,
        diagnostic: Some("STARTUP_SRCENTRY_FILE_EXIST"),
        tests: &["config_lang::paths::tests::a_startup_entry_must_name_a_frozen_file"],
    },
    VendorRule {
        id: "startup-profile-file-exists",
        file: "tools/hvigor/hvigor-ohos-plugin/src/tasks/process-startup-config.js",
        version: INVENTORY_IDE_VERSION,
        method: "ProcessStartupConfig.checkResReferenceConfig",
        fields: &["module.appStartup"],
        context: "module",
        phase: RulePhase::Startup,
        in_schema: false,
        selector: Some("app-startup-profile"),
        expressibility: Expressibility::Path,
        diagnostic: Some("STARTUP_CONFIG_FILE_NOT_EXIST"),
        tests: &["config_lang::paths::tests::a_declared_startup_profile_must_exist"],
    },
];

/// Why an expressible-in-standard-Schema rule is still uncovered.
///
/// The batch moved every recorded entry into `STANDARD_SCHEMA_RULES`, so
/// the table is empty. It stays as the fail-closed place for a future rule the
/// vendor Schema does not state and no overlay yet declares: an uncovered rule
/// without a reason would redden the inventory gate.
pub const STATIC_SCHEMA_GAPS: &[(&str, &str)] = &[];

/// The recorded reason an uncovered rule cannot be expressed today, if any.
///
/// A `NotExpressible` rule carries its reason in the variant. A rule that a
/// standard Schema keyword could state but the vendor Schema does not is
/// covered by [`STATIC_SCHEMA_GAPS`]. An uncovered rule with neither is a gap
/// in the inventory itself, and the gate fails.
pub fn uncovered_reason(rule: &VendorRule) -> Option<&'static str> {
    match rule.expressibility {
        Expressibility::NotExpressible { reason } => Some(reason),
        Expressibility::StaticSchema => STATIC_SCHEMA_GAPS
            .iter()
            .find(|(id, _)| *id == rule.id)
            .map(|(_, reason)| *reason),
        _ => None,
    }
}

/// The number of non-Schema obligations the inventory contributes to the
/// completeness ledger.
///
/// One per rule, not one per field: the obligation is "this vendor rule has a
/// declared expression and a diagnostic token". Whether the expression has a
/// real test is tracked separately by [`uncovered_rules`], so an unbound rule
/// raises the gap count instead of hiding in the denominator.
pub const fn non_schema_obligations() -> usize {
    INVENTORY.len()
}

/// The number of inventoried rules hapx does **not** express (and therefore
/// cannot bind a test to) today.
///
/// This is the honest half of the ledger: a rule counted as an obligation but
/// not covered is a gap, and the gate pins the gap count instead of pretending
/// the denominator is satisfied. Adding a rule without an expression or test
/// moves this number and fails the pin.
pub fn uncovered_rules() -> usize {
    INVENTORY
        .iter()
        .filter(|rule| {
            matches!(rule.expressibility, Expressibility::NotExpressible { .. })
                || rule.tests.is_empty()
        })
        .count()
}

/// The combined completeness denominator 's Schema-field ledger and this
/// inventory contribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerObligations {
    /// Schema field/branch/offset obligations, measured by the Schema matrix.
    pub schema: usize,
    /// Vendor non-Schema rule obligations, measured by [`INVENTORY`].
    pub non_schema: usize,
    /// How many of [`Self::non_schema`] have no hapx expression or test.
    pub non_schema_uncovered: usize,
}

impl LedgerObligations {
    /// The one denominator the completeness gate asserts.
    pub const fn total(&self) -> usize {
        self.schema + self.non_schema
    }

    /// The covered part of the merged denominator.
    pub const fn covered(&self) -> usize {
        self.total() - self.non_schema_uncovered
    }
}

/// Combine the Schema-side and non-Schema-side denominators.
///
/// This is the merge asks for: the gate cannot pass by covering every
/// Schema field while an inventory rule has no expression, diagnostic or test.
/// The uncovered count is part of the struct rather than folded into a single
/// "total", so a gap cannot be mistaken for coverage.
pub fn ledger(schema_obligations: usize) -> LedgerObligations {
    LedgerObligations {
        schema: schema_obligations,
        non_schema: non_schema_obligations(),
        non_schema_uncovered: uncovered_rules(),
    }
}

/// The surveyed file a rule cites, when the citation resolves at `version`.
///
/// The key is `(path, version)`: one build's copy of a file is not another
/// build's, and a rule transcribed from one must not resolve against the other.
pub fn surveyed_file(path: &str, version: &str) -> Option<&'static SurveyedFile> {
    surveyed_file_in(SURVEYED_FILES, path, version)
}

/// The same lookup over an arbitrary table, so a caller (and the test that
/// proves multi-version selection) can pass a synthetic survey without mutating
/// the crate table.
pub fn surveyed_file_in<'files>(
    files: &'files [SurveyedFile],
    path: &str,
    version: &str,
) -> Option<&'files SurveyedFile> {
    files
        .iter()
        .find(|file| file.path == path && file.version == version)
}

/// Whether `text` is exactly 64 hex characters.
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_cites_a_surveyed_file_and_a_complete_identity() {
        for rule in INVENTORY {
            let file = surveyed_file(rule.file, rule.version).unwrap_or_else(|| {
                panic!("{} cites `{}`, which is not surveyed", rule.id, rule.file)
            });
            assert_eq!(
                rule.version, file.version,
                "{}: the rule and its surveyed bytes name different builds",
                rule.id
            );
            assert!(
                is_sha256_hex(file.sha256),
                "{}: `{}` is not a 64-hex digest",
                rule.id,
                file.sha256
            );
            assert!(!rule.method.is_empty(), "{}", rule.id);
            assert!(!rule.fields.is_empty(), "{}", rule.id);
            assert!(!rule.context.is_empty(), "{}", rule.id);
            assert!(
                rule.diagnostic.is_some_and(|code| !code.is_empty()),
                "{}: a surveyed rule must name the vendor diagnostic it emits",
                rule.id
            );
        }
    }

    /// Resolve a qualified test identifier to the crate-relative source file and
    /// function name it names. A target-level name (`config_lsp_paths`) is not
    /// enough: the gate below opens the file and reads the function.
    fn resolve_test(test: &str) -> Option<(String, String)> {
        if let Some(function) = test.strip_prefix("config_lsp_paths::") {
            return Some((
                "tests/protocol/configuration/paths.rs".to_string(),
                function.to_string(),
            ));
        }
        let rest = test.strip_prefix("config_lang::")?;
        let (module, function) = rest.rsplit_once("::tests::")?;
        Some((
            format!("src/config_lang/{}.rs", module.replace("::", "/")),
            function.to_string(),
        ))
    }

    /// The source of one `#[test]` function, from its `fn` line to the next
    /// function in the same module.
    ///
    /// A bare name is not binding evidence: the item must carry `#[test]`, and
    /// the caller checks that the body really publishes the rule's field (and,
    /// for SDK rules, asserts a diagnostic outcome). This is what keeps a rule
    /// from hiding behind a generic membership test that never touches its own
    /// field.
    fn test_function_source<'source>(source: &'source str, function: &str) -> Option<&'source str> {
        let marker = format!("fn {function}(");
        let start = source.find(&marker)?;
        let before = &source[..start];
        let attribute = before.rfind("#[test]")?;
        // The attribute must belong to *this* function: another function
        // between the last `#[test]` and this `fn` means this one is not a
        // test.
        let between = &before[attribute..];
        if between.contains("\nfn ") || between.contains("\n    fn ") {
            return None;
        }
        let rest = &source[start..];
        let next_function = [rest.find("\nfn "), rest.find("\n    fn ")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(rest.len());
        Some(&rest[..next_function])
    }

    /// The leaf segment of an inventory field (`build-profile.compileSdkVersion`
    /// -> `compileSdkVersion`), the token a binding test has to publish.
    fn field_leaf(field: &str) -> &str {
        field
            .rsplit('.')
            .next()
            .unwrap_or(field)
            .trim_end_matches("[]")
    }

    /// `(path, version)` is the survey key. Two builds of the same file are two
    /// entries, and a rule only resolves against the build it was transcribed
    /// from.
    #[test]
    fn a_surveyed_file_is_keyed_by_path_and_version() {
        const FIRST: &str = "0000000000000000000000000000000000000000000000000000000000000001";
        const SECOND: &str = "0000000000000000000000000000000000000000000000000000000000000002";
        let files = [
            SurveyedFile {
                path: "vendor/rule.js",
                version: "26.0.0.851",
                surface: VendorSurface::HvigorScript,
                sha256: FIRST,
            },
            SurveyedFile {
                path: "vendor/rule.js",
                version: "26.0.0.900",
                surface: VendorSurface::HvigorScript,
                sha256: SECOND,
            },
        ];
        assert_eq!(
            surveyed_file_in(&files, "vendor/rule.js", "26.0.0.851")
                .expect("the first build")
                .sha256,
            FIRST
        );
        assert_eq!(
            surveyed_file_in(&files, "vendor/rule.js", "26.0.0.900")
                .expect("the second build")
                .sha256,
            SECOND
        );
        assert!(surveyed_file_in(&files, "vendor/rule.js", "26.0.1.000").is_none());
        assert!(surveyed_file_in(&files, "vendor/other.js", "26.0.0.851").is_none());

        for rule in INVENTORY {
            let file = surveyed_file(rule.file, rule.version)
                .unwrap_or_else(|| panic!("{} does not resolve in {}", rule.id, rule.version));
            assert_eq!(file.version, rule.version, "{}", rule.id);
            assert_eq!(file.version, INVENTORY_IDE_VERSION, "{}", rule.id);
        }
    }

    #[test]
    fn every_expressible_rule_names_a_test_that_really_exercises_it() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for rule in INVENTORY {
            let expressed = matches!(
                rule.expressibility,
                Expressibility::Relation
                    | Expressibility::Sdk
                    | Expressibility::Path
                    | Expressibility::Collection
            ) || rule.in_schema;
            if expressed {
                assert!(
                    !rule.tests.is_empty(),
                    "{} is expressed by hapx but names no binding test",
                    rule.id
                );
            }
            let mut bodies = String::new();
            for test in rule.tests {
                let (path, function) = resolve_test(test).unwrap_or_else(|| {
                    panic!("{}: `{test}` is not a resolvable qualified test", rule.id)
                });
                let source = std::fs::read_to_string(root.join(&path)).unwrap_or_else(|error| {
                    panic!("{}: `{test}` names unreadable `{path}`: {error}", rule.id)
                });
                let body = test_function_source(&source, &function).unwrap_or_else(|| {
                    panic!(
                        "{}: `{test}` is not a `#[test]` function in `{path}`",
                        rule.id
                    )
                });
                bodies.push_str(body);
            }
            // An overlay-expressed rule is only bound when a test constructs
            // that rule: its own field must appear in a binding test's body.
            if matches!(
                rule.expressibility,
                Expressibility::Relation | Expressibility::Sdk
            ) {
                for field in rule.fields {
                    let leaf = field_leaf(field);
                    assert!(
                        bodies.contains(leaf),
                        "{}: no binding test publishes its field `{field}`",
                        rule.id
                    );
                }
            }
            // A sdk rule's test must also reach the diagnostic path, not only
            // the satisfied one.
            if matches!(rule.expressibility, Expressibility::Sdk) {
                assert!(
                    bodies.contains("diagnostic_message") || bodies.contains("is_violation"),
                    "{}: no binding test asserts a diagnostic outcome",
                    rule.id
                );
            }
        }
    }

    #[test]
    fn every_static_schema_rule_is_declared_by_a_standard_overlay() {
        use super::super::overlay::STANDARD_SCHEMA_RULES;
        for rule in INVENTORY {
            if !matches!(rule.expressibility, Expressibility::StaticSchema) {
                continue;
            }
            assert!(
                STANDARD_SCHEMA_RULES
                    .iter()
                    .any(|declared| declared.id == rule.id),
                "{}: a static-schema rule needs a STANDARD_SCHEMA_RULES declaration",
                rule.id
            );
        }
        for declared in STANDARD_SCHEMA_RULES {
            assert!(
                INVENTORY.iter().any(|rule| rule.id == declared.id),
                "{}: an overlay declaration needs an inventory entry",
                declared.id
            );
        }
    }

    #[test]
    fn a_path_rule_binds_to_a_declared_selector_and_no_other_rule_names_one() {
        use super::super::overlay::PATH_FAMILY;
        let mut path_rules = 0usize;
        for rule in INVENTORY {
            if matches!(rule.expressibility, Expressibility::Path) {
                path_rules += 1;
                let selector = rule
                    .selector
                    .unwrap_or_else(|| panic!("{}: a path rule must name its selector", rule.id));
                assert!(
                    PATH_FAMILY.field(selector).is_some(),
                    "{}: `{selector}` is not a declared path field",
                    rule.id
                );
                assert!(
                    PATH_FAMILY
                        .selectors
                        .iter()
                        .any(|candidate| candidate.field == selector),
                    "{}: no selector binds `{selector}`",
                    rule.id
                );
            } else {
                assert!(
                    rule.selector.is_none(),
                    "{} names a selector it does not evaluate",
                    rule.id
                );
            }
        }
        assert_eq!(
            path_rules, 7,
            "the seven path-boundary rules bind declared selectors"
        );
    }

    #[test]
    fn rule_ids_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for rule in INVENTORY {
            assert!(seen.insert(rule.id), "duplicate inventory id `{}`", rule.id);
        }
    }

    #[test]
    fn an_expressible_rule_names_a_family_the_vocabulary_reserves() {
        use super::super::overlay::{PATH_FAMILY, SemanticFamily};
        for rule in INVENTORY {
            match rule.expressibility {
                Expressibility::StaticSchema => {
                    assert!(
                        rule.diagnostic.is_some(),
                        "{}: a static rule still reports a token",
                        rule.id
                    );
                }
                Expressibility::Relation | Expressibility::Sdk | Expressibility::Collection => {
                    let token = rule.expressibility.family_token().expect("mapped");
                    let family =
                        SemanticFamily::from_token(token).expect("a reserved family token");
                    assert!(
                        family.implemented(),
                        "{} maps to `{token}`, which has no evaluator",
                        rule.id
                    );
                }
                Expressibility::Path => {
                    assert_eq!(
                        rule.expressibility.family_token(),
                        Some("path"),
                        "{}",
                        rule.id
                    );
                    // A path rule's expression is a *specific* declared field
                    // bound by a specific selector, not "the family is non-empty".
                    let selector = rule
                        .selector
                        .expect("a path rule names its declared selector");
                    assert!(
                        PATH_FAMILY.field(selector).is_some(),
                        "{}: `{selector}` is not declared",
                        rule.id
                    );
                    assert!(
                        PATH_FAMILY
                            .selectors
                            .iter()
                            .any(|candidate| candidate.field == selector),
                        "{}: no selector binds `{selector}`",
                        rule.id
                    );
                }
                Expressibility::NotExpressible { reason } => {
                    assert!(
                        reason.len() > 20,
                        "{}: a not-expressible rule must say why",
                        rule.id
                    );
                    assert!(
                        rule.selector.is_none(),
                        "{}: a gap cannot pretend to name a selector",
                        rule.id
                    );
                }
            }
            if rule.in_schema {
                assert!(
                    matches!(rule.expressibility, Expressibility::StaticSchema),
                    "{}: only a static rule can already be stated by the vendor Schema",
                    rule.id
                );
            }
        }
    }

    /// Every uncovered rule states why it is uncovered: a `NotExpressible`
    /// reason, or a recorded vendor-Schema gap. A rule that is neither
    /// expressed nor explained is exactly the silent coverage claim the
    /// inventory exists to prevent.
    #[test]
    fn every_uncovered_rule_records_why_it_is_uncovered() {
        for rule in super::INVENTORY {
            let uncovered = matches!(
                rule.expressibility,
                super::Expressibility::NotExpressible { .. }
            ) || rule.tests.is_empty();
            if uncovered {
                let reason = super::uncovered_reason(rule)
                    .unwrap_or_else(|| panic!("{} is uncovered without a reason", rule.id));
                assert!(!reason.is_empty(), "{} has an empty reason", rule.id);
            }
        }
        // Every inventoried rule now has a declaration and a binding test: five
        // SDK, two relation, five standard-Schema, five collection and seven
        // path rules. The gap count is zero, and the denominator still 24.
        assert_eq!(super::uncovered_rules(), 0);
    }

    #[test]
    fn the_inventory_is_pinned_and_every_rule_is_bound() {
        // The counts are literals: adding a rule, a surveyed file or an
        // uninvestigated file without updating this test reddens the gate
        // instead of silently shrinking the claim.
        assert_eq!(INVENTORY.len(), 24, "surveyed vendor rules");
        assert_eq!(SURVEYED_FILES.len(), 12, "surveyed vendor files");
        assert_eq!(
            UNINVESTIGATED_FILES.len(),
            7,
            "explicitly uninvestigated files"
        );
        assert_eq!(non_schema_obligations(), 24);
        assert_eq!(ledger(9801).total(), 9801 + 24);
        // No inventoried rule is uncovered: the standard-Schema batch and this
        // collection/path batch close the 20 baseline gaps without shrinking
        // the 24-rule denominator.
        assert_eq!(uncovered_rules(), 0);

        let phases: std::collections::BTreeMap<&'static str, usize> =
            INVENTORY
                .iter()
                .fold(Default::default(), |mut counts, rule| {
                    *counts.entry(rule.phase.name()).or_default() += 1;
                    counts
                });
        assert_eq!(phases.get("build").copied(), Some(19));
        assert_eq!(phases.get("startup").copied(), Some(5));
        assert_eq!(phases.get("ide").copied(), None);

        let expressibility: std::collections::BTreeMap<&'static str, usize> = INVENTORY
            .iter()
            .fold(Default::default(), |mut counts, rule| {
                *counts.entry(rule.expressibility.name()).or_default() += 1;
                counts
            });
        assert_eq!(expressibility.get("overlay-relation").copied(), Some(2));
        assert_eq!(expressibility.get("overlay-sdk").copied(), Some(5));
        assert_eq!(expressibility.get("overlay-path").copied(), Some(7));
        assert_eq!(expressibility.get("overlay-collection").copied(), Some(5));
        assert_eq!(expressibility.get("static-schema").copied(), Some(5));
        assert_eq!(expressibility.get("not-expressible").copied(), None);
    }

    #[test]
    fn the_uninvestigated_list_is_explicit_and_disjoint_from_the_survey() {
        assert!(!UNINVESTIGATED_FILES.is_empty());
        for file in UNINVESTIGATED_FILES {
            assert!(!file.path.is_empty());
            assert!(
                file.reason.len() > 20,
                "{}: an uninvestigated file must say why",
                file.path
            );
            assert!(
                SURVEYED_FILES
                    .iter()
                    .all(|surveyed| surveyed.path != file.path),
                "{}: a file cannot be both surveyed and uninvestigated",
                file.path
            );
        }
        // The digests are the build's, not a second copy of the same file.
        let mut digests = std::collections::BTreeSet::new();
        for file in SURVEYED_FILES {
            assert!(is_sha256_hex(file.sha256), "{}", file.path);
            assert!(
                digests.insert(file.sha256),
                "{}: two surveyed files share one digest",
                file.path
            );
        }
        assert_eq!(INVENTORY_IDE_VERSION, "26.0.0.851");
    }

    #[test]
    fn an_unknown_file_or_id_is_absent_rather_than_guessed() {
        assert!(surveyed_file("tools/hvigor/does/not/exist.js", INVENTORY_IDE_VERSION).is_none());
        assert!(surveyed_file("", INVENTORY_IDE_VERSION).is_none());
        assert!(!is_sha256_hex("short"));
        assert!(!is_sha256_hex(
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ));
    }

    /// Opt in with `HAPX_CONFIG_INVENTORY_ROOT=/path/to/DevEco-Studio.app/Contents`
    /// to re-check every recorded digest against a real installation. Without
    /// the variable the test is hermetic: no installation is read, and the
    /// default gate never depends on one.
    #[test]
    fn an_opt_in_oracle_rechecks_every_recorded_digest() {
        use sha2::{Digest, Sha256};
        let Ok(root) = std::env::var("HAPX_CONFIG_INVENTORY_ROOT") else {
            return;
        };
        let root = std::path::Path::new(&root);
        for file in SURVEYED_FILES {
            let path = root.join(file.path);
            let bytes =
                std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let digest: [u8; 32] = Sha256::digest(&bytes).into();
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(hex, file.sha256, "{} moved or changed", file.path);
        }
        println!(
            "inventory oracle re-checked {} files at {}",
            SURVEYED_FILES.len(),
            INVENTORY_IDE_VERSION
        );
    }

    #[test]
    fn a_schema_field_obligation_and_a_non_schema_rule_are_different_denominators() {
        // "All Schema fields covered" is not "all vendor rules covered": the
        // merged ledger keeps both numbers and never folds one into the other.
        let merged = ledger(9801);
        assert_eq!(merged.schema, 9801);
        assert_eq!(merged.non_schema, 24);
        assert_eq!(merged.non_schema_uncovered, 0);
        assert_eq!(merged.covered(), merged.total());
        assert_ne!(merged.total(), merged.schema);
        assert_ne!(merged.total(), merged.non_schema);
    }
}
