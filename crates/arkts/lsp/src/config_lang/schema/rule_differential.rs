//! The non-Schema rule differential.
//!
//! The Schema differential ([`super::differential_measure`]) compares hapx's
//! Schema evaluator against the vendor's ajv. It cannot say anything about the
//! 24 vendor rules a JSON Schema cannot express — the version checks, the
//! collection checks and the path-boundary rules the inventory records. This
//! module owns their measurement:
//!
//! * [`hapx_rule_verdicts`] evaluates every case through the **production**
//!   declarations and evaluators (`RELATION_RULES`, `SDK_RULES`,
//!   `STANDARD_SCHEMA_RULES`, `COLLECTION_RULES`, `PATH_RULES`), never through a
//!   second transcription;
//! * [`measure`] compares those verdicts with the recorded vendor answer and
//!   classifies each case as consistent, an intentional hapx enhancement, a
//!   defect, or not executed.
//!
//! The vendor answer is recorded, not re-derived: `tests/reference/config_rules/`
//! holds the baseline a real DevEco Studio 26.0.0.851 produced by driving the
//! distribution's own `validate-util.js` and `process-startup-config.js`. The
//! default test replays that archive, so a missing installation cannot fake a
//! pass; collecting a new baseline is an explicit, identity-checked opt-in.
//!
//! # Why Unknown is a defect here
//!
//! The inventory rules are vendor-equivalent: the vendor answered, and hapx must
//! answer the same accept/reject question. A hapx `Unknown` is not a pass — it
//! is the absence of an answer where the vendor proved one — so the differential
//! counts it as a defect rather than hiding it behind "incomplete facts". Only a
//! hapx-owned convention (the resource-kind rules, marked `RuleOrigin::Hapx`)
//! can be an intentional enhancement, and those are not part of the 24.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::config_lang::paths::{
    ConfigPathRef, PathIndex, PathInputs, PathModule, build_path_index, path_references,
    path_rule_findings,
};
use crate::config_lang::schema::collection::{COLLECTION_RULES, evaluate_collections};
use crate::config_lang::schema::compile_standard_overlays;
use crate::config_lang::schema::overlay::RuleOutcome as OverlayOutcome;
use crate::config_lang::schema::overlay::{
    ConfigFacts, FA_MODULE_CONFIG_CONTEXT, FactValue, RELATION_RULES, RelationLimits,
    RelationOutcome, RuleOutcome, SDK_RULES, SdkApiLevel, SdkComponent, SdkFactProvenance,
    SdkFactSet, SdkFactSource, SdkMinimumTable, SdkOutcome, SdkThresholdTable, evaluate,
    evaluate_sdk,
};
use crate::config_lang::schema::overlay_facts::{
    APP_CONTEXT, BUILD_PROFILE_CONTEXT, ConfigFactDocument, FORM_CONFIG_CONTEXT,
    HVIGOR_CONFIG_CONTEXT, MODULE_BUILD_PROFILE_CONTEXT, MODULE_CONTEXT, OH_PACKAGE_CONTEXT,
    config_facts,
};
use crate::config_lang::syntax::ConfigDocument;
use crate::config_lang::{ConfigDialect, ConfigLayout, ConfigLimits, ConfigRole};

/// The differential's own protocol version.
pub const RULE_DIFFERENTIAL_SCHEMA: u32 = 1;

/// The classification tokens the report uses.
pub const CONSISTENT: &str = "consistent";
pub const INTENTIONAL_ENHANCEMENT: &str = "intentional-enhancement";
pub const DEFECT: &str = "defect";
pub const NOT_EXECUTED: &str = "not-executed";

/// How one case's hapx answer is named in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Satisfied,
    NotApplicable(String),
    Violated(String),
    Unknown(String),
    NotExecuted(String),
}

impl Verdict {
    fn token(&self) -> &'static str {
        match self {
            Verdict::Satisfied => "satisfied",
            Verdict::NotApplicable(_) => "not-applicable",
            Verdict::Violated(_) => "violated",
            Verdict::Unknown(_) => "unknown",
            Verdict::NotExecuted(_) => "not-executed",
        }
    }

    /// The accept/reject answer the vendor's own verdict is compared with.
    ///
    /// `NotApplicable` is an explicit accept: the vendor's own branch did not
    /// fire either. `Unknown` and `NotExecuted` have no counterpart.
    fn normalized(&self) -> &'static str {
        match self {
            Verdict::Satisfied | Verdict::NotApplicable(_) => "pass",
            Verdict::Violated(_) => "fail",
            Verdict::Unknown(_) => "unknown",
            Verdict::NotExecuted(_) => "not-executed",
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Verdict::NotApplicable(detail)
            | Verdict::Violated(detail)
            | Verdict::Unknown(detail)
            | Verdict::NotExecuted(detail) => Some(detail),
            Verdict::Satisfied => None,
        }
    }
}

impl From<RuleOutcome> for Verdict {
    fn from(outcome: RuleOutcome) -> Verdict {
        match outcome {
            RuleOutcome::Satisfied => Verdict::Satisfied,
            RuleOutcome::NotApplicable { detail } => Verdict::NotApplicable(detail),
            RuleOutcome::Violated { detail } => Verdict::Violated(detail),
            RuleOutcome::Unknown { reason } => Verdict::Unknown(reason),
        }
    }
}

impl From<RelationOutcome> for Verdict {
    fn from(outcome: RelationOutcome) -> Verdict {
        match outcome {
            RelationOutcome::Satisfied => Verdict::Satisfied,
            RelationOutcome::Violated { detail } => Verdict::Violated(detail),
            RelationOutcome::Unknown { reason } => Verdict::Unknown(reason),
        }
    }
}

impl From<SdkOutcome> for Verdict {
    fn from(outcome: SdkOutcome) -> Verdict {
        match outcome {
            SdkOutcome::Satisfied => Verdict::Satisfied,
            SdkOutcome::NotApplicable { detail } => Verdict::NotApplicable(detail),
            SdkOutcome::Violated { detail } => Verdict::Violated(detail),
            SdkOutcome::Unknown { reason } => Verdict::Unknown(reason),
        }
    }
}

/// The recorded vendor facts a case's SDK rules read.
///
/// The baseline records the extracted values and their citation; it never
/// carries the vendor's bytes. A row the baseline omits is simply not published,
/// and the rule answers `Unknown` — the same thing a load with missing facts
/// does.
struct CaseSdk<'a> {
    case: &'a Value,
    provenance: Option<SdkFactProvenance>,
}

impl CaseSdk<'_> {
    fn provenance_of(&self, row: &str) -> SdkFactProvenance {
        let cited = &self.case["sdk"]["provenance"];
        SdkFactProvenance {
            file: cited["file"].as_str().unwrap_or("unknown").to_string(),
            method: format!("{} ({row})", cited["method"].as_str().unwrap_or("unknown")),
            version: cited["version"].as_str().unwrap_or("unknown").to_string(),
            sha256: cited["sha256"].as_str().unwrap_or("").to_string(),
        }
    }

    fn component(&self) -> Option<SdkComponent> {
        match self.case["sdk"]["component"].as_str()? {
            "hms" => Some(SdkComponent::Hms),
            "openharmony" => Some(SdkComponent::OpenHarmony),
            _ => None,
        }
    }

    fn api_level(&self) -> Option<SdkApiLevel> {
        self.case["sdk"]["apiLevel"]
            .as_u64()
            .and_then(|level| u32::try_from(level).ok())
            .map(SdkApiLevel)
    }

    fn set(&self, section: &str, row: &str) -> Option<SdkFactSet> {
        let values = self.case["sdk"][section][row].as_array()?;
        let values: Vec<String> = values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect();
        Some(SdkFactSet::new(values, self.provenance_of(row)))
    }
}

impl SdkFactSource for CaseSdk<'_> {
    fn component(&self, _context: &str) -> Option<SdkComponent> {
        self.component()
    }

    fn api_level(&self, _context: &str) -> Option<SdkApiLevel> {
        self.api_level()
    }

    fn matrix(&self, _context: &str, row: &str) -> Option<SdkFactSet> {
        self.set("matrix", row)
    }

    fn minimum(&self, _context: &str, row: &str) -> Option<SdkMinimumTable> {
        let entries = self.case["sdk"]["minimum"][row].as_array()?;
        let entries: Vec<(SdkApiLevel, SdkApiLevel)> = entries
            .iter()
            .filter_map(|entry| {
                Some((
                    SdkApiLevel(u32::try_from(entry[0].as_u64()?).ok()?),
                    SdkApiLevel(u32::try_from(entry[1].as_u64()?).ok()?),
                ))
            })
            .collect();
        Some(SdkMinimumTable::new(entries, self.provenance_of(row)))
    }

    fn threshold(&self, _context: &str, row: &str) -> Option<SdkThresholdTable> {
        let entries = self.case["sdk"]["threshold"][row].as_object()?;
        let entries: Vec<(String, SdkApiLevel)> = entries
            .iter()
            .filter_map(|(branch, level)| {
                Some((
                    branch.clone(),
                    SdkApiLevel(u32::try_from(level.as_u64()?).ok()?),
                ))
            })
            .collect();
        Some(SdkThresholdTable::new(entries, self.provenance_of(row)))
    }

    fn classification(&self, _context: &str, row: &str) -> Option<SdkFactSet> {
        self.set("classification", row)
    }

    fn provenance(&self, _context: &str) -> Option<SdkFactProvenance> {
        self.provenance.clone()
    }
}

/// Map a manifest role name to the role it names.
fn role_named(name: &str) -> Option<ConfigRole> {
    ConfigRole::ALL
        .iter()
        .copied()
        .find(|role| role.name() == name)
}

/// The fact context a fixture path contributes to.
fn context_for(path: &str) -> Option<&'static str> {
    if path == "hvigor/hvigor-config.json5" {
        return Some(HVIGOR_CONFIG_CONTEXT);
    }
    if path == "oh-package.json5" {
        return Some(OH_PACKAGE_CONTEXT);
    }
    if path == "build-profile.json5" {
        return Some(BUILD_PROFILE_CONTEXT);
    }
    if path == "AppScope/app.json5" {
        return Some(APP_CONTEXT);
    }
    if path.ends_with("/build-profile.json5") {
        return Some(MODULE_BUILD_PROFILE_CONTEXT);
    }
    if path.ends_with("/module.json5") {
        return Some(MODULE_CONTEXT);
    }
    if path.ends_with("/src/main/config.json") {
        return Some(FA_MODULE_CONFIG_CONTEXT);
    }
    if path.ends_with("/form_config.json") {
        return Some(FORM_CONFIG_CONTEXT);
    }
    None
}

/// The configuration facts a case's files and explicit fact overrides publish.
fn case_facts(case: &Value) -> ConfigFacts {
    let mut documents: Vec<ConfigFactDocument<'_>> = Vec::new();
    if let Some(files) = case["files"].as_object() {
        for (path, text) in files {
            let Some(context) = context_for(path) else {
                continue;
            };
            let Some(text) = text.as_str() else {
                continue;
            };
            documents.push(ConfigFactDocument { context, text });
        }
    }
    let mut facts = config_facts(documents);
    if let Some(overrides) = case["facts"].as_object() {
        for (context, fields) in overrides {
            let Some(fields) = fields.as_object() else {
                continue;
            };
            for (path, value) in fields {
                let segments: Vec<&str> = path.split('.').collect();
                let fact = match value {
                    Value::Null => FactValue::Unknown("the fixture marks the fact unknown"),
                    Value::String(text) => FactValue::Text(text.clone()),
                    other => FactValue::Text(other.to_string()),
                };
                facts.insert(context, &segments, fact);
            }
        }
    }
    facts
}

/// The document a case evaluates, parsed with the production syntax layer.
fn case_document(case: &Value) -> Option<ConfigDocument> {
    let path = case["document"].as_str()?;
    let text = case["files"][path].as_str()?;
    let dialect = match case["dialect"].as_str().unwrap_or("json5") {
        "json" => ConfigDialect::Json,
        _ => ConfigDialect::Json5,
    };
    Some(ConfigDocument::parse(text, dialect))
}

/// A path rule's project shape, built from the case's declared layout.
fn case_layout(case: &Value) -> ConfigLayout {
    let project_root = PathBuf::from("/fixture/project");
    let mut roots = Vec::new();
    let mut types = Vec::new();
    let mut dirs = Vec::new();
    if let Some(modules) = case["layout"]["modules"].as_array() {
        for module in modules {
            let root = project_root.join(module["root"].as_str().unwrap_or(""));
            roots.push(root.clone());
            if let Some(kind) = module["type"].as_str() {
                types.push((root.clone(), kind.to_string()));
            }
            if let Some(resources) = module["resourceDirs"].as_array() {
                dirs.push((
                    root.clone(),
                    resources
                        .iter()
                        .filter_map(|dir| dir.as_str())
                        .map(|dir| project_root.join(dir))
                        .collect::<Vec<PathBuf>>(),
                ));
            }
        }
    }
    let startup_profiles = case["layout"]["startupProfiles"]
        .as_array()
        .map(|profiles| {
            profiles
                .iter()
                .filter_map(|profile| profile.as_str())
                .map(|profile| project_root.join(profile))
                .collect::<Vec<PathBuf>>()
        })
        .unwrap_or_default();
    ConfigLayout::new(project_root, roots).with_module_facts(startup_profiles, types, dirs)
}

/// The frozen path index a case's file tree proves.
fn case_index(case: &Value, layout: &ConfigLayout) -> PathIndex {
    let mut inputs = PathInputs {
        project_root: layout.project_root().to_path_buf(),
        modules: layout
            .module_roots()
            .iter()
            .map(|root| PathModule {
                name: root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("module")
                    .to_string(),
                root: root.clone(),
            })
            .collect(),
        ..PathInputs::default()
    };
    if let Some(files) = case["files"].as_object() {
        for path in files.keys() {
            let file = inputs.project_root.join(path);
            // The fixture's tree is fully known: every directory above a file
            // is enumerated, so an absent entry below it is proven absent.
            let mut parent = file.parent();
            while let Some(dir) = parent {
                if !dir.starts_with(&inputs.project_root) {
                    break;
                }
                inputs.enumerated.insert(dir.to_path_buf());
                if dir == inputs.project_root {
                    break;
                }
                parent = dir.parent();
            }
            inputs.files.insert(file);
        }
    }
    // The declared resource directories are proven directories (the fixture
    // declares them), and enumerating one proves whether a child exists.
    for module in case["layout"]["modules"].as_array().into_iter().flatten() {
        for dir in module["resourceDirs"].as_array().into_iter().flatten() {
            let Some(dir) = dir.as_str() else { continue };
            let dir = inputs.project_root.join(dir);
            inputs.dirs.insert(dir.clone());
            inputs.enumerated.insert(dir.clone());
            let mut parent = dir.parent();
            while let Some(path) = parent {
                if !path.starts_with(&inputs.project_root) {
                    break;
                }
                inputs.enumerated.insert(path.to_path_buf());
                if path == inputs.project_root {
                    break;
                }
                parent = path.parent();
            }
        }
    }
    for dir in case["layout"]["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|module| module["resourceDirs"].as_array().into_iter().flatten())
        .filter_map(|dir| dir.as_str())
    {
        let profile = inputs.project_root.join(dir).join("base/profile");
        inputs.enumerated.insert(profile.clone());
        let mut parent = profile.parent();
        while let Some(path) = parent {
            if !path.starts_with(&inputs.project_root) {
                break;
            }
            inputs.enumerated.insert(path.to_path_buf());
            if path == inputs.project_root {
                break;
            }
            parent = path.parent();
        }
    }
    for path in case["layout"]["startupProfiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
    {
        let profile = inputs.project_root.join(path);
        if let Some(parent) = profile.parent() {
            inputs.enumerated.insert(parent.to_path_buf());
        }
    }
    if let Some(dir) = case["layout"]["enumerated"].as_array() {
        for path in dir.iter().filter_map(|path| path.as_str()) {
            inputs.enumerated.insert(inputs.project_root.join(path));
        }
    }
    if let Some(dir) = case["layout"]["absent"].as_array() {
        for path in dir.iter().filter_map(|path| path.as_str()) {
            inputs.absent.insert(inputs.project_root.join(path));
        }
    }
    build_path_index(&inputs)
}

/// The production rule that expresses an inventory rule, by family.
///
/// The `/1` suffix is the declaration revision: a rule is bound only when the
/// production list carries that exact id. A missing declaration is reported as
/// `not-executed` — the measured result for an inventory entry the codebase does
/// not actually ship.
fn production_rule<'a, T>(
    rules: &'a [T],
    case: &Value,
    fallback_id: &str,
    id_of: impl Fn(&T) -> &'a str,
) -> Option<&'a T> {
    let expected = case["production"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("{fallback_id}/1"));
    rules.iter().find(|rule| id_of(rule) == expected)
}

fn verdict_for_relation(case: &Value, rule_id: &str) -> Verdict {
    let Some(rule) = production_rule(RELATION_RULES, case, rule_id, |rule| rule.id) else {
        return Verdict::NotExecuted(format!(
            "no production `relation` declaration carries `{rule_id}/1`"
        ));
    };
    let Some(role) = role_named(case["role"].as_str().unwrap_or("")) else {
        return Verdict::NotExecuted("the case names no known role".into());
    };
    if rule.role != role {
        return Verdict::NotApplicable(format!(
            "the declaration is scoped to `{}`, not `{role:?}`",
            rule.role.name()
        ));
    }
    let facts = case_facts(case);
    if let Err(error) = rule.validate() {
        return Verdict::Unknown(format!("the declaration is malformed: {error}"));
    }
    evaluate(&rule.spec, &facts, &RelationLimits::default()).into()
}

fn verdict_for_sdk(case: &Value, rule_id: &str) -> Verdict {
    let Some(rule) = production_rule(SDK_RULES, case, rule_id, |rule| rule.id) else {
        return Verdict::NotExecuted(format!(
            "no production `sdk` declaration carries `{rule_id}/1`"
        ));
    };
    let Some(role) = role_named(case["role"].as_str().unwrap_or("")) else {
        return Verdict::NotExecuted("the case names no known role".into());
    };
    let facts = case_facts(case);
    let sdk = CaseSdk {
        case,
        provenance: Some(case_sdk_provenance(case)),
    };
    match evaluate_sdk(rule, role, &facts, &sdk, &RelationLimits::default()) {
        Ok(verdict) => verdict.outcome.into(),
        Err(error) => Verdict::Unknown(format!("the declaration is malformed: {error}")),
    }
}

fn case_sdk_provenance(case: &Value) -> SdkFactProvenance {
    let cited = &case["sdk"]["provenance"];
    SdkFactProvenance {
        file: cited["file"].as_str().unwrap_or("unknown").to_string(),
        method: cited["method"].as_str().unwrap_or("unknown").to_string(),
        version: cited["version"].as_str().unwrap_or("unknown").to_string(),
        sha256: cited["sha256"].as_str().unwrap_or("").to_string(),
    }
}

fn verdict_for_standard_schema(case: &Value, rule_id: &str) -> Verdict {
    let Some(role) = role_named(case["role"].as_str().unwrap_or("")) else {
        return Verdict::NotExecuted("the case names no known role".into());
    };
    let limits = ConfigLimits::default();
    let Ok(overlays) = compile_standard_overlays(role, &limits) else {
        return Verdict::Unknown("the standard Schema overlays could not be compiled".into());
    };
    let Some(overlay) = overlays.iter().find(|overlay| overlay.rule_id == rule_id) else {
        return Verdict::NotExecuted(format!(
            "no standard-Schema overlay declares `{rule_id}` for `{}`",
            role.name()
        ));
    };
    let Some(document) = case_document(case) else {
        return Verdict::NotExecuted("the case's document is not in its file table".into());
    };
    let diagnostics = overlay.diagnostics(&document, &limits, &[]);
    match diagnostics.first() {
        Some(diagnostic) => Verdict::Violated(diagnostic.message.clone()),
        None => Verdict::Satisfied,
    }
}

fn verdict_for_collection(case: &Value, rule_id: &str) -> Verdict {
    let Some(rule) = production_rule(COLLECTION_RULES, case, rule_id, |rule| rule.id) else {
        return Verdict::NotExecuted(format!(
            "no production `collection` declaration carries `{rule_id}/1`"
        ));
    };
    let Some(role) = role_named(case["role"].as_str().unwrap_or("")) else {
        return Verdict::NotExecuted("the case names no known role".into());
    };
    let facts = case_facts(case);
    let sdk = CaseSdk {
        case,
        provenance: Some(case_sdk_provenance(case)),
    };
    match evaluate_collections(rule, role, &facts, &sdk, &RelationLimits::default()) {
        Ok(verdicts) => {
            // A multi-collection rule reports one verdict per violating
            // collection; the case is violated when any of them is.
            let mut violated: Option<String> = None;
            let mut unknown: Option<String> = None;
            for verdict in verdicts {
                match verdict.outcome {
                    OverlayOutcome::Violated { detail } => violated = violated.or(Some(detail)),
                    OverlayOutcome::Unknown { reason } => unknown = unknown.or(Some(reason)),
                    OverlayOutcome::Satisfied | OverlayOutcome::NotApplicable { .. } => {}
                }
            }
            match (violated, unknown) {
                (Some(detail), _) => Verdict::Violated(detail),
                (None, Some(reason)) => Verdict::Unknown(reason),
                (None, None) => Verdict::Satisfied,
            }
        }
        Err(error) => Verdict::Unknown(format!("the declaration is malformed: {error}")),
    }
}

fn verdict_for_path(case: &Value, rule_id: &str) -> Verdict {
    let Some(role) = role_named(case["role"].as_str().unwrap_or("")) else {
        return Verdict::NotExecuted("the case names no known role".into());
    };
    let Some(document_path) = case["document"].as_str() else {
        return Verdict::NotExecuted("the case names no document".into());
    };
    let Some(document) = case_document(case) else {
        return Verdict::NotExecuted("the case's document is not in its file table".into());
    };
    let layout = case_layout(case);
    let index = case_index(case, &layout);
    let facts = case_facts(case);
    let path = layout.project_root().join(document_path);
    let references: Vec<ConfigPathRef> = path_references(&document, role, &path, &layout);
    let findings = path_rule_findings(role, &document, &path, &layout, &index, &facts, &references);
    let expected = format!("{rule_id}/1");
    let mut matched = 0usize;
    let mut violated: Option<String> = None;
    let mut unknown: Option<String> = None;
    let mut not_applicable: Option<String> = None;
    for finding in findings
        .iter()
        .filter(|finding| finding.rule_id == expected)
    {
        matched += 1;
        match &finding.outcome {
            RuleOutcome::Violated { detail } => {
                violated.get_or_insert_with(|| detail.clone());
            }
            RuleOutcome::Unknown { reason } => {
                unknown.get_or_insert_with(|| reason.clone());
            }
            RuleOutcome::NotApplicable { detail } => {
                not_applicable.get_or_insert_with(|| detail.clone());
            }
            RuleOutcome::Satisfied => {}
        }
    }
    if matched == 0 {
        return Verdict::NotExecuted(format!(
            "the path rule `{expected}` produced no finding for `{document_path}`"
        ));
    }
    if let Some(detail) = violated {
        return Verdict::Violated(detail);
    }
    if let Some(reason) = unknown {
        return Verdict::Unknown(reason);
    }
    if let Some(detail) = not_applicable {
        return Verdict::NotApplicable(detail);
    }
    Verdict::Satisfied
}

/// Evaluate one case through its family's production evaluator.
fn verdict_for(case: &Value, family: &str) -> Verdict {
    let Some(rule) = case["rule"].as_str() else {
        return Verdict::NotExecuted("the case names no rule".into());
    };
    match family {
        "relation" => verdict_for_relation(case, rule),
        "sdk" => verdict_for_sdk(case, rule),
        "standard-schema" => verdict_for_standard_schema(case, rule),
        "collection" => verdict_for_collection(case, rule),
        "path" => verdict_for_path(case, rule),
        other => Verdict::NotExecuted(format!("unknown rule family `{other}`")),
    }
}

/// Evaluate every case in the manifest through the production declarations.
///
/// Pure: the manifest carries the fixture files and the recorded SDK facts, and
/// nothing here reads a disk or an installation.
pub fn hapx_rule_verdicts(manifest: &Value) -> Value {
    let mut cases = Vec::new();
    for rule in manifest["rules"].as_array().expect("manifest rules") {
        let rule_id = rule["id"].as_str().expect("rule id");
        let family = rule["family"].as_str().expect("rule family");
        for case in rule["cases"].as_array().expect("rule cases") {
            // A rule-level field (role, document, production id) is the
            // default for every case; a case may override it for a fixture
            // that exercises another document.
            let mut view = case.clone();
            for key in ["role", "document", "production"] {
                if view.get(key).is_none() {
                    view[key] = rule[key].clone();
                }
            }
            view["rule"] = json!(rule_id);
            let verdict = verdict_for(&view, family);
            cases.push(json!({
                "rule": rule_id,
                "case": case["id"],
                "intent": case["intent"],
                "outcome": verdict.token(),
                "normalized": verdict.normalized(),
                "detail": verdict.detail(),
            }));
        }
    }
    json!({
        "schemaVersion": RULE_DIFFERENTIAL_SCHEMA,
        "generatedBy": "crates/arkts/lsp/src/config_lang/schema/rule_differential.rs::hapx_rule_verdicts",
        "cases": cases,
    })
}

/// Compare hapx's production verdicts with the recorded vendor answers.
///
/// The vendor side is data: it was recorded by
/// `tests/reference/config_rules/config_rules_oracle.js` against the installed
/// distribution. The comparison is therefore between an independently produced
/// answer and hapx's own evaluator, never between two runs of the same code.
pub fn measure(manifest: &Value, baseline: &Value) -> Value {
    let hapx = hapx_rule_verdicts(manifest);
    let mut hapx_cases: BTreeMap<(&str, &str), &Value> = BTreeMap::new();
    for case in hapx["cases"].as_array().expect("hapx cases") {
        hapx_cases.insert(
            (
                case["rule"].as_str().expect("rule"),
                case["case"].as_str().expect("case"),
            ),
            case,
        );
    }

    let mut cases = Vec::new();
    let mut by_rule: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut classification_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut defects: Vec<Value> = Vec::new();
    let mut not_executed: Vec<Value> = Vec::new();
    let mut executed_rules: Vec<String> = Vec::new();

    for rule in manifest["rules"].as_array().expect("manifest rules") {
        let rule_id = rule["id"].as_str().expect("rule id");
        let family = rule["family"].as_str().expect("rule family");
        let expected_token = rule["vendor"]["diagnostic"].as_str();
        let counters = by_rule.entry(rule_id.to_string()).or_default();
        let mut any_executed = false;
        for case in rule["cases"].as_array().expect("rule cases") {
            let case_id = case["id"].as_str().expect("case id");
            let recorded = baseline["rules"]
                .as_array()
                .expect("baseline rules")
                .iter()
                .find(|recorded| recorded["id"] == json!(rule_id))
                .and_then(|recorded| {
                    recorded["cases"]
                        .as_array()
                        .expect("baseline cases")
                        .iter()
                        .find(|recorded| recorded["id"] == json!(case_id))
                })
                .unwrap_or_else(|| panic!("the baseline has no `{rule_id}` case `{case_id}`"));
            let vendor_outcome = recorded["outcome"]
                .as_str()
                .expect("the recorded vendor outcome");
            let vendor_token = recorded["token"].as_str();
            let Some(hapx_case) = hapx_cases.get(&(rule_id, case_id)) else {
                panic!("hapx did not evaluate `{rule_id}` case `{case_id}`");
            };
            let hapx_outcome = hapx_case["normalized"].as_str().expect("normalized");

            let (classification, difference) = match hapx_outcome {
                "not-executed" => (
                    NOT_EXECUTED,
                    json!({
                        "kind": "not-executed",
                        "reason": hapx_case["detail"],
                    }),
                ),
                "unknown" => (
                    DEFECT,
                    json!({
                        "kind": "hapx-unknown",
                        "reason": hapx_case["detail"],
                    }),
                ),
                "pass" if vendor_outcome == "pass" => (CONSISTENT, Value::Null),
                "fail" if vendor_outcome == "fail" => {
                    // Both rejected; the reason semantics must also agree.
                    if expected_token.is_some() && vendor_token != expected_token {
                        (
                            DEFECT,
                            json!({
                                "kind": "reason-differs",
                                "expected": expected_token,
                                "vendor": vendor_token,
                            }),
                        )
                    } else {
                        (CONSISTENT, Value::Null)
                    }
                }
                "fail" => (
                    DEFECT,
                    json!({
                        "kind": "hapx-false-positive",
                        "vendor": vendor_outcome,
                    }),
                ),
                _ => (
                    DEFECT,
                    json!({
                        "kind": "hapx-false-negative",
                        "vendor": vendor_outcome,
                        "vendorToken": vendor_token,
                    }),
                ),
            };
            if classification != NOT_EXECUTED {
                any_executed = true;
            }
            *counters.entry(classification.to_string()).or_insert(0) += 1;
            *classification_counts
                .entry(classification.to_string())
                .or_insert(0) += 1;
            if classification == DEFECT {
                defects.push(json!({
                    "rule": rule_id,
                    "case": case_id,
                    "difference": difference,
                }));
            }
            if classification == NOT_EXECUTED {
                not_executed.push(json!({"rule": rule_id, "case": case_id}));
            }
            let mut record = json!({
                "rule": rule_id,
                "family": family,
                "case": case_id,
                "intent": case["intent"],
                "vendor": {
                    "outcome": vendor_outcome,
                    "token": vendor_token,
                    "method": rule["vendor"]["method"],
                },
                "hapx": {
                    "outcome": hapx_case["outcome"],
                    "normalized": hapx_outcome,
                    "detail": hapx_case["detail"],
                },
                "classification": classification,
                "difference": difference,
            });
            // A case whose facts are not the fixture's own document records
            // the vendor bytes they came from; the report can then attribute
            // an injected window to its two sources.
            if let Some(sources) = case.get("sources") {
                record["sources"] = sources.clone();
            }
            cases.push(record);
        }
        if any_executed && !executed_rules.iter().any(|rule| rule == rule_id) {
            executed_rules.push(rule_id.to_string());
        }
    }

    let rules: Vec<String> = manifest["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .map(|rule| rule["id"].as_str().expect("rule id").to_string())
        .collect();
    let not_executed_rules: Vec<String> = rules
        .iter()
        .filter(|rule| !executed_rules.contains(rule))
        .cloned()
        .collect();

    json!({
        "schemaVersion": RULE_DIFFERENTIAL_SCHEMA,
        "generatedBy": "crates/arkts/lsp/src/config_lang/schema/rule_differential.rs::measure",
        "reference": baseline["reference"],
        "denominators": {
            "rules": rules.len(),
            "rulesExecuted": executed_rules.len(),
            "rulesNotExecuted": not_executed_rules,
            "cases": cases.len(),
        },
        "classificationCounts": classification_counts,
        "byRule": by_rule,
        "defects": defects,
        "notExecuted": not_executed,
        "cases": cases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Value {
        json!({
            "rules": [
                {
                    "id": "hybrid-device-types",
                    "family": "collection",
                    "role": "module-manifest",
                    "production": "device-types-no-rich-lite-mix/1",
                    "document": "entry/src/main/module.json5",
                    "vendor": {"diag": "x", "method": "ValidateUtil.validateHybridDeviceTypes", "diagnostic": "INCONSISTENT_DEVICE_TYPES"},
                    "cases": [
                        {
                            "id": "hybrid-device-types/mixed",
                            "intent": "invalid",
                            "files": {"entry/src/main/module.json5": "{\"module\":{\"deviceTypes\":[\"phone\",\"lite Wearable\"]}}"},
                            "sdk": {
                                "component": "hms",
                                "apiLevel": 12,
                                "classification": {
                                    "device-types.rich": ["phone", "tablet"],
                                    "device-types.lite": ["lite Wearable", "router"]
                                },
                                "provenance": {"file": "validate-util.js", "method": "validate-util", "version": "26.0.0.851", "sha256": "0000000000000000000000000000000000000000000000000000000000000000"}
                            }
                        }
                    ]
                }
            ]
        })
    }

    #[test]
    fn the_production_collection_rule_reports_the_mixed_collection_as_a_violation() {
        let verdicts = hapx_rule_verdicts(&manifest());
        assert_eq!(verdicts["cases"][0]["outcome"], json!("violated"));
        assert_eq!(verdicts["cases"][0]["normalized"], json!("fail"));
    }

    #[test]
    fn a_missing_production_declaration_is_not_executed_and_never_a_pass() {
        let mut manifest = manifest();
        manifest["rules"][0]["id"] = json!("a-rule-the-codebase-does-not-ship");
        manifest["rules"][0]
            .as_object_mut()
            .expect("the rule")
            .remove("production");
        let verdicts = hapx_rule_verdicts(&manifest);
        assert_eq!(verdicts["cases"][0]["outcome"], json!("not-executed"));
        assert_eq!(verdicts["cases"][0]["normalized"], json!("not-executed"));
    }

    #[test]
    fn a_recorded_vendor_rejection_hapx_cannot_reproduce_is_a_defect() {
        let baseline = json!({
            "reference": {"devecoVersion": "26.0.0.851"},
            "rules": [{
                "id": "hybrid-device-types",
                "cases": [{"id": "hybrid-device-types/mixed", "outcome": "pass", "token": null}]
            }]
        });
        let differential = measure(&manifest(), &baseline);
        assert_eq!(differential["cases"][0]["classification"], json!(DEFECT));
        assert_eq!(
            differential["cases"][0]["difference"]["kind"],
            json!("hapx-false-positive")
        );
        assert_eq!(differential["defects"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn agreement_is_recorded_as_consistent_with_the_vendor_token() {
        let baseline = json!({
            "reference": {"devecoVersion": "26.0.0.851"},
            "rules": [{
                "id": "hybrid-device-types",
                "cases": [{"id": "hybrid-device-types/mixed", "outcome": "fail", "token": "INCONSISTENT_DEVICE_TYPES"}]
            }]
        });
        let differential = measure(&manifest(), &baseline);
        assert_eq!(
            differential["cases"][0]["classification"],
            json!(CONSISTENT)
        );
        assert_eq!(differential["defects"].as_array().map(Vec::len), Some(0));
    }
}
