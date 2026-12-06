//! The configuration-validator differential: what hapx answers, measured
//! against what the vendor's own validator answered.
//!
//! This module owns the *measurement*, which is pure: it is handed the case
//! manifest, the blessed vendor baseline, and an already-loaded
//! [`SchemaRegistry`], and it returns the differential as a
//! [`serde_json::Value`]. Every side effect — reading the manifest and the
//! baseline from disk, loading the registry from a toolchain, writing the
//! differential file, blessing it — belongs to the caller, which is the
//! `#[ignore]`d test in `tests/oracles/config_validator.rs`. That split is what
//! keeps the differential measurable without an installation: the offline
//! replay reads committed files, and the re-measurement is opt-in.
//!
//! The comparison vocabulary, the keyword ↔ code map and the path projection
//! all live in this module's other half (see [`hapx_keyword_for`] and friends),
//! so there is exactly one mapping to review.
//!
//! # What is compared
//!
//! A vendor finding is (keyword, normalized instancePath, missing property,
//! property name, severity). A hapx finding is (keyword, path, severity), where
//! the path is the vendor's own dotted spelling produced by projecting the
//! diagnostic's byte range through `Cst::path_of`. The English messages are
//! deliberately excluded: the contract compares these fields, not the vendor's
//! wording.
//!
//! # How a difference is classified
//!
//!   * a (keyword, path) both sides report is compared by multiplicity;
//!   * a path only one side reports, while the other side reported the same
//!     *keyword* elsewhere, is a `location-differs` — the same defect named at a
//!     different granularity, paired positionally;
//!   * a keyword only one side reports at all is a `vendor-only` false negative
//!     or a `hapx-only` false positive.
//!
//! Grouping by keyword before pairing is what keeps the honest answer: comparing
//! raw (keyword, path) pairs would score every granularity difference as both a
//! false negative and a false positive, which is what the issue asks to avoid.
//!
//! # The syntax caliber
//!
//! Schema assertions are only reachable for a document hapx considers
//! *structurally complete*, so a comparison that only looks at findings is blind
//! exactly where hapx's parser and the vendor's reader disagree: both sides then
//! report nothing and the case reads as agreement. Every case is therefore also
//! measured on its own parser verdict — [`hapx_syntax_verdict`] against the
//! archived `vendor.parser.ok` — and a disagreement is archived as a
//! [`syntax_difference`] owned by [`known_syntax_divergences`].
//!
//! The two verdicts are *not* the same question as the tolerant tree's own error
//! list, and the archive keeps both so the difference is visible rather than
//! averaged away: `syn-bom` produces a `json5-unexpected-token` CST error at
//! byte 0 while the semantic parse still succeeds, and `syn-empty-text` is the
//! mirror image — a clean tree with no semantic value at all. Each corpus row in
//! `syntaxAudit.rows` therefore carries the tree's error codes **and** byte
//! ranges (`cstErrors`, beside the count), the semantic error and both verdicts,
//! and the two derived lists classify those rows; a caliber difference that only
//! existed in a count could not be re-checked against the text.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::config_lang::syntax::ConfigDocument;
use crate::config_lang::{
    ConfigDialect, ConfigLimits, ConfigRole, SchemaRegistry, evaluate_diagnostic_codes,
    keyword_to_hapx_code, load_registry, normalized_hapx_finding, role_for, unescape_pointer_token,
};

/// Measure hapx against the recorded vendor answer and build the differential.
///
/// Pure with respect to everything it is handed: the registry is already
/// loaded, and the vendor answer comes from the committed baseline. The only
/// effect is the returned value.
pub fn measure(manifest: &Value, baseline: &Value, registry: &SchemaRegistry) -> Value {
    let cases = manifest["cases"].as_array().expect("manifest cases");
    let vendor_cases = baseline["cases"].as_array().expect("baseline cases");
    assert_eq!(
        cases.len(),
        vendor_cases.len(),
        "the manifest and the baseline must cover the same cases"
    );

    let mut differences: Vec<Value> = Vec::new();
    let mut by_role: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut by_family: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut vendor_keywords: BTreeMap<String, usize> = BTreeMap::new();
    let mut syntax_only = 0usize;
    let mut syntax_rows: Vec<Value> = Vec::new();
    let mut syntax_differences: Vec<Value> = Vec::new();
    let mut cst_clean_but_incomplete: Vec<String> = Vec::new();
    let mut cst_dirty_but_complete: Vec<String> = Vec::new();

    for (case, vendor) in cases.iter().zip(vendor_cases) {
        assert_eq!(case["id"], vendor["id"], "manifest and baseline order");
        let id = case["id"].as_str().expect("case id").to_string();
        let role_name = case["hapxRole"]
            .as_str()
            .unwrap_or("(no hapx role)")
            .to_string();
        let family = case["mutation"]
            .as_str()
            .map(|mutation| {
                mutation
                    .split(':')
                    .next()
                    .unwrap_or(mutation)
                    .trim()
                    .to_string()
            })
            .unwrap_or_else(|| "unspecified".to_string());
        let role_counter = by_role.entry(role_name.clone()).or_insert((0, 0));
        role_counter.0 += 1;
        let family_counter = by_family.entry(family).or_insert((0, 0));
        family_counter.0 += 1;

        // The syntax caliber is measured for **every** case, before any role or
        // registry gate: whether hapx's own reader accepts the text is a fact
        // about the document, not about the schema family it names, and it is
        // the gate the schema comparison silently depends on.
        let text = case["instance"].as_str().expect("instance text");
        let dialect_name = case["dialect"].as_str().unwrap_or("json");
        let hapx_verdict = hapx_syntax_verdict(text, dialect_name);
        let cst_error_count = hapx_verdict["cstErrors"]
            .as_array()
            .expect("cstErrors")
            .len();
        let complete = hapx_verdict["structurallyComplete"] == json!(true);
        if cst_error_count == 0 && !complete {
            cst_clean_but_incomplete.push(id.clone());
        }
        if cst_error_count > 0 && complete {
            cst_dirty_but_complete.push(id.clone());
        }
        syntax_rows.push(json!({
            "case": id,
            "schemaKey": case["schemaKey"],
            "hapxRole": case["hapxRole"],
            "dialect": dialect_name,
            "vendorParserOk": vendor["parser"]["ok"],
            "structurallyComplete": complete,
            "cstErrorCount": cst_error_count,
            "cstErrors": hapx_verdict["cstErrors"].clone(),
            "hapxSemanticError": hapx_verdict["semanticError"].clone(),
        }));
        if let Some(difference) = syntax_difference(case, vendor, &hapx_verdict) {
            syntax_differences.push(difference);
        }

        if vendor["parser"]["ok"] != json!(true) {
            // The vendor's own reader rejected this text, so there is no schema
            // answer to compare. Counted under its family, compared under no
            // family.
            syntax_only += 1;
            continue;
        }

        let Some(role) = role_for(&role_name) else {
            // The vendor validates a schema family hapx claims no role for.
            // Archived as an uncovered role, never silently dropped.
            continue;
        };
        if registry.identity(role).is_none() {
            // hapx has the role but no verified schema for this installation,
            // so there is nothing to compare.
            continue;
        }

        let dialect = match dialect_name {
            "json" => ConfigDialect::Json,
            _ => ConfigDialect::Json5,
        };
        let document = ConfigDocument::parse(text, dialect);
        let hapx: Vec<Value> = registry
            .validate(&document, role)
            .iter()
            .map(|diagnostic| normalized_hapx_finding(diagnostic, &document))
            .collect();
        let vendor_findings = vendor["vendor"]["findings"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        role_counter.1 += 1;
        family_counter.1 += 1;
        for finding in &vendor_findings {
            let keyword = finding["keyword"].as_str().expect("keyword").to_string();
            *vendor_keywords.entry(keyword).or_insert(0) += 1;
        }

        // --- classify the two answer sets ---------------------------------
        // A vendor finding is (keyword, normalized path, ...). A hapx finding
        // is (keyword, path, severity). The comparison is per keyword:
        //
        //   * a path both sides report is compared by multiplicity, because
        //     "hapx reports this defect once where the vendor reports it four
        //     times" is a real difference;
        //   * a path only one side reports is a location difference when the
        //     other side reported the *same keyword* somewhere else — the same
        //     defect named at a different granularity, which is what the issue
        //     asks to archive as a positioning difference rather than as a
        //     false positive or a false negative;
        //   * and it is a false positive or a false negative when the other
        //     side did not report the keyword at all.
        let mut vendor_groups: BTreeMap<&str, BTreeMap<String, usize>> = BTreeMap::new();
        for finding in &vendor_findings {
            let keyword = finding["keyword"].as_str().expect("keyword");
            let path = unescape_pointer_token(finding["normalizedPath"].as_str().unwrap_or(""));
            *vendor_groups
                .entry(keyword)
                .or_default()
                .entry(path)
                .or_insert(0) += 1;
        }
        let mut hapx_groups: BTreeMap<&str, BTreeMap<String, usize>> = BTreeMap::new();
        for answer in &hapx {
            let keyword = answer["keyword"].as_str().unwrap_or("(unmapped)");
            let path = answer["path"].as_str().unwrap_or("").to_string();
            *hapx_groups
                .entry(keyword)
                .or_default()
                .entry(path)
                .or_insert(0) += 1;
        }

        // Every keyword either side reported.
        let mut keywords: Vec<&str> = vendor_groups.keys().copied().collect();
        for keyword in hapx_groups.keys() {
            if !keywords.contains(keyword) {
                keywords.push(keyword);
            }
        }
        keywords.sort_unstable();

        for keyword in keywords {
            let vendor_paths = vendor_groups.get(keyword).cloned().unwrap_or_default();
            let hapx_paths = hapx_groups.get(keyword).cloned().unwrap_or_default();
            let vendor_finding = |path: &str| {
                vendor_findings
                    .iter()
                    .find(|finding| {
                        finding["keyword"] == json!(keyword)
                            && unescape_pointer_token(
                                finding["normalizedPath"].as_str().unwrap_or(""),
                            ) == path
                    })
                    .expect("the vendor finding")
            };
            let hapx_answer = |path: &str| {
                hapx.iter()
                    .find(|answer| {
                        answer["keyword"].as_str().unwrap_or("(unmapped)") == keyword
                            && answer["path"].as_str().unwrap_or("") == path
                    })
                    .expect("the hapx answer")
            };

            // 1. Paths both sides reported: the multiplicity at that path.
            for (path, vendor_count) in &vendor_paths {
                let Some(hapx_count) = hapx_paths.get(path) else {
                    continue;
                };
                if hapx_count == vendor_count {
                    continue;
                }
                differences.push(json!({
                    "case": id,
                    "role": role_name,
                    "kind": "location-differs",
                    "keyword": keyword,
                    "hapxKeyword": keyword,
                    "path": path,
                    "vendorPath": vendor_finding(path)["instancePath"],
                    "vendorSeverity": vendor_finding(path)["severity"],
                    "hapxSeverity": hapx_answer(path)["severity"],
                    "vendorCount": vendor_count,
                    "hapxCount": hapx_count,
                    "message": hapx_answer(path)["message"],
                }));
            }

            // 2. The leftovers on each side, in a stable order.
            let mut vendor_leftover: Vec<(&String, usize)> = vendor_paths
                .iter()
                .filter(|(path, _)| !hapx_paths.contains_key(*path))
                .map(|(path, count)| (path, *count))
                .collect();
            vendor_leftover.sort();
            let mut hapx_leftover: Vec<(&String, usize)> = hapx_paths
                .iter()
                .filter(|(path, _)| !vendor_paths.contains_key(*path))
                .map(|(path, count)| (path, *count))
                .collect();
            hapx_leftover.sort();

            if vendor_paths.is_empty() {
                // Only hapx reported this keyword: a false positive.
                for (path, count) in &hapx_leftover {
                    for sequence in 0..*count {
                        differences.push(json!({
                            "case": id,
                            "role": role_name,
                            "kind": "hapx-only",
                            "keyword": hapx_answer(path)["hapxCode"],
                            "hapxKeyword": keyword,
                            "path": path,
                            "vendorPath": null,
                            "vendorCount": 0,
                            "hapxCount": count,
                            "sequence": sequence,
                            "message": hapx_answer(path)["message"],
                        }));
                    }
                }
                continue;
            }
            if hapx_paths.is_empty() {
                // Only the vendor reported this keyword: a false negative.
                for (path, count) in &vendor_leftover {
                    for sequence in 0..*count {
                        differences.push(json!({
                            "case": id,
                            "role": role_name,
                            "kind": "vendor-only",
                            "keyword": keyword,
                            "hapxKeyword": keyword_to_hapx_code(keyword).unwrap_or("none"),
                            "path": path,
                            "vendorPath": vendor_finding(path)["instancePath"],
                            "vendorSeverity": vendor_finding(path)["severity"],
                            "vendorLocation": vendor_finding(path)["location"],
                            "missingProperty": vendor_finding(path)["missingProperty"],
                            "propertyName": vendor_finding(path)["propertyName"],
                            "vendorCount": count,
                            "hapxCount": 0,
                            "sequence": sequence,
                        }));
                    }
                }
                continue;
            }

            // 3. Both sides reported the keyword, but at different paths: the
            //    same defect named at a different granularity. Pair the leftovers
            //    positionally, and keep whatever is left over after pairing as a
            //    genuine false positive or false negative.
            let paired = vendor_leftover.len().min(hapx_leftover.len());
            for index in 0..paired {
                let (vendor_path, vendor_count) = vendor_leftover[index];
                let (hapx_path, hapx_count) = hapx_leftover[index];
                differences.push(json!({
                    "case": id,
                    "role": role_name,
                    "kind": "location-differs",
                    "keyword": keyword,
                    "hapxKeyword": keyword,
                    "path": hapx_path,
                    "vendorPath": vendor_finding(vendor_path)["instancePath"],
                    "vendorSeverity": vendor_finding(vendor_path)["severity"],
                    "hapxSeverity": hapx_answer(hapx_path)["severity"],
                    "vendorCount": vendor_count,
                    "hapxCount": hapx_count,
                    "message": hapx_answer(hapx_path)["message"],
                }));
            }
            for (vendor_path, count) in &vendor_leftover[paired..] {
                for sequence in 0..*count {
                    differences.push(json!({
                        "case": id,
                        "role": role_name,
                        "kind": "vendor-only",
                        "keyword": keyword,
                        "hapxKeyword": keyword_to_hapx_code(keyword).unwrap_or("none"),
                        "path": vendor_path,
                        "vendorPath": vendor_finding(vendor_path)["instancePath"],
                        "vendorSeverity": vendor_finding(vendor_path)["severity"],
                        "vendorLocation": vendor_finding(vendor_path)["location"],
                        "missingProperty": vendor_finding(vendor_path)["missingProperty"],
                        "propertyName": vendor_finding(vendor_path)["propertyName"],
                        "vendorCount": count,
                        "hapxCount": 0,
                        "sequence": sequence,
                    }));
                }
            }
            for (hapx_path, count) in &hapx_leftover[paired..] {
                for sequence in 0..*count {
                    differences.push(json!({
                        "case": id,
                        "role": role_name,
                        "kind": "hapx-only",
                        "keyword": hapx_answer(hapx_path)["hapxCode"],
                        "hapxKeyword": keyword,
                        "path": hapx_path,
                        "vendorPath": null,
                        "vendorCount": 0,
                        "hapxCount": count,
                        "sequence": sequence,
                        "message": hapx_answer(hapx_path)["message"],
                    }));
                }
            }
        }
    }

    let unrepresented: Vec<String> = vendor_keywords
        .iter()
        .filter(|(keyword, _)| keyword_to_hapx_code(keyword).is_none())
        .map(|(keyword, count)| format!("{keyword} ({count})"))
        .collect();
    let keyword_map: BTreeMap<String, Value> = vendor_keywords
        .iter()
        .map(|(keyword, count)| {
            (
                keyword.clone(),
                json!({
                    "hapxCode": keyword_to_hapx_code(keyword).unwrap_or("none"),
                    "vendorFindings": count,
                }),
            )
        })
        .collect();

    let uncovered_roles: Vec<String> = cases
        .iter()
        .filter(|case| role_for(case["hapxRole"].as_str().unwrap_or("")).is_none())
        .filter_map(|case| case["hapxRole"].as_str().map(str::to_string))
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .collect();

    let mut differences = json!(differences);
    differences
        .as_array_mut()
        .expect("differences")
        .sort_by_key(|difference| {
            (
                difference["case"].as_str().unwrap_or_default().to_string(),
                difference["kind"].as_str().unwrap_or_default().to_string(),
                difference["keyword"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                difference["path"].as_str().unwrap_or_default().to_string(),
                difference["sequence"].as_u64().unwrap_or(0),
            )
        });

    let coverage_by_role: BTreeMap<String, Value> = by_role
        .into_iter()
        .map(|(role, (cases, compared))| (role, json!({"cases": cases, "compared": compared})))
        .collect();
    let coverage_by_family: BTreeMap<String, Value> = by_family
        .into_iter()
        .map(|(family, (cases, compared))| (family, json!({"cases": cases, "compared": compared})))
        .collect();

    json!({
        "schemaVersion": 1,
        "blessed": false,
        "generatedBy": "crates/arkts/lsp/src/config_lang/schema/differential_measure.rs::measure",
        "caseKind": "config-schema-differential",
        "reference": {
            "devecoVersion": baseline["reference"]["devecoVersion"],
            "devecoBuild": baseline["reference"]["devecoBuild"],
            "ajvPackageVersion": baseline["reference"]["ajvPackageVersion"],
            "ajvDistSha256": baseline["reference"]["ajvDistSha256"],
            "validatorStoreSha256": baseline["reference"]["validatorStoreSha256"],
            "validateUtilSha256": baseline["reference"]["validateUtilSha256"],
            "jsonUtilSha256": baseline["reference"]["jsonUtilSha256"],
            "sourceOfTruth": baseline["reference"]["sourceOfTruth"],
        },
        "requestSha256": baseline["requestSha256"],
        "hapxSchemaIdentities": schema_identities(registry),
        "hapxDiagnosticCodes": evaluate_diagnostic_codes()
            .iter()
            .map(|code| json!(code))
            .collect::<Vec<Value>>(),
        "unrepresentedVendorKeywords": unrepresented,
        "keywordMap": keyword_map,
        "differenceCount": differences.as_array().map(Vec::len).unwrap_or(0),
        "differences": differences,
        "knownDivergences": known_divergences(),
        "syntaxDivergences": {
            "comparedCases": syntax_rows.len(),
            "differenceCount": syntax_differences.len(),
            "differences": syntax_differences,
            "knownDivergences": known_syntax_divergences(),
        },
        "syntaxAudit": {
            "rows": syntax_rows,
            "cstCleanButSemanticallyIncomplete": cst_clean_but_incomplete,
            "cstDirtyButStructurallyComplete": cst_dirty_but_complete,
        },
        "coverage": {
            "byRole": coverage_by_role,
            "byMutationFamily": coverage_by_family,
            "syntaxOnlyCases": syntax_only,
            "uncoveredRoles": uncovered_roles,
        },
    })
}

/// The hapx schema identity per role, so the differential records which bytes
/// hapx answered from and can be cross-checked against the entry-point table.
fn schema_identities(registry: &SchemaRegistry) -> Value {
    let mut roles = serde_json::Map::new();
    for role in ConfigRole::ALL {
        roles.insert(
            role.name().to_string(),
            match registry.identity(*role) {
                Some(identity) => json!({
                    "product": identity.product.name(),
                    "dialect": identity.dialect.name(),
                    "version": identity.version,
                    "sha256": identity.sha256_hex(),
                    "origin": identity.origin,
                }),
                None => json!(null),
            },
        );
    }
    Value::Object(roles)
}

/// The direction of a syntax difference, said from hapx's point of view.
///
/// The two directions are separate archived classes because they mean opposite
/// things: `hapx-rejects-vendor-accepts` is a document the vendor accepts and
/// hapx silently answers nothing for, which is the failure this caliber exists
/// to expose.
const HAPX_REJECTS_VENDOR_ACCEPTS: &str = "hapx-rejects-vendor-accepts";
const HAPX_ACCEPTS_VENDOR_REJECTS: &str = "hapx-accepts-vendor-rejects";

/// hapx's own parser verdict for one case, in the differential's vocabulary.
///
/// `structurallyComplete` is [`ConfigDocument::is_structurally_complete`], the
/// same gate the schema evaluator reads, so a text the vendor's reader accepted
/// and hapx's `json5` crate rejected can never be counted as schema agreement.
/// The tolerant tree's own diagnostics are recorded beside it — code and byte
/// range — because the two can disagree in both directions, and that disagreement
/// is itself evidence a boolean alone would hide.
///
/// The dialect shapes the tolerant tree only: the semantic parse always goes
/// through the `json5` crate (see [`ConfigDocument::parse_with_limits`]), so the
/// completeness verdict is dialect-independent.
pub fn hapx_syntax_verdict(instance: &str, dialect: &str) -> Value {
    let dialect = match dialect {
        "json" => ConfigDialect::Json,
        _ => ConfigDialect::Json5,
    };
    let document = ConfigDocument::parse(instance, dialect);
    let cst_errors: Vec<Value> = document
        .syntax_diagnostics()
        .iter()
        .map(|diagnostic| {
            json!({
                "code": diagnostic.code,
                "start": u32::from(diagnostic.range.start()),
                "end": u32::from(diagnostic.range.end()),
            })
        })
        .collect();
    json!({
        "structurallyComplete": document.is_structurally_complete(),
        "cstErrors": cst_errors,
        "semanticError": document.semantic_error(),
    })
}

/// One case's syntax disagreement, or `None` when the two parsers agree.
///
/// The comparison is the whole of the syntax caliber: `vendor.parser.ok` against
/// [`ConfigDocument::is_structurally_complete`], on every case, including the
/// cases whose `hapxRole` hapx claims no schema for. A role gate must never hide
/// a syntax disagreement.
pub fn syntax_difference(case: &Value, vendor: &Value, hapx: &Value) -> Option<Value> {
    let vendor_ok = vendor["parser"]["ok"] == json!(true);
    let hapx_ok = hapx["structurallyComplete"] == json!(true);
    if vendor_ok == hapx_ok {
        return None;
    }
    Some(json!({
        "case": case["id"],
        "direction": if vendor_ok {
            HAPX_REJECTS_VENDOR_ACCEPTS
        } else {
            HAPX_ACCEPTS_VENDOR_REJECTS
        },
        "schemaKey": case["schemaKey"],
        "hapxRole": case["hapxRole"],
        "dialect": case["dialect"],
        "vendorParser": vendor["parser"],
        "hapxParser": hapx,
    }))
}

/// The accepted syntax divergences, each with the reason it is accepted.
///
/// This is the review surface of the syntax caliber, exactly as
/// [`known_divergences`] is the review surface of the schema comparison: a
/// measured syntax disagreement stops being a disagreement only by being named
/// here with a reason, and the test asserts the bijection in both directions.
/// A rule that names cases owns exactly those cases; there is deliberately no
/// blanket rule for either direction, because pre-accepting a class nobody has
/// measured would be the same false agreement this caliber was added to remove.
fn known_syntax_divergences() -> Value {
    json!([
        {
            "direction": HAPX_REJECTS_VENDOR_ACCEPTS,
            "cases": ["syn-lone-surrogate"],
            "reason": "a measured false negative of the hapx syntax layer, archived \
                rather than fixed here: the vendor's own reader accepts a lone escaped \
                surrogate (`{\"src\":[\"\\ud800\"]}`) and answers `valid`, while hapx's \
                `json5` crate rejects the escape and `ConfigDocument::is_structurally_complete` \
                is false. Because `SchemaRegistry::validate` answers nothing for an \
                incomplete document, the schema channel reports zero findings on both \
                sides and the case used to read as agreement; this rule is what makes \
                the disagreement owned instead. The tolerant tree still exists, so a \
                future editor-facing fix belongs in the syntax layer's escape handling, \
                not in this oracle."
        }
    ])
}

/// The accepted divergences, each with the reason it is accepted.
///
/// This is the review surface of the differential: a measured difference stops
/// being a difference only by being named here with a reason, and the test
/// asserts the bijection in both directions.
///
/// Three families are accepted because the two sides are answering compatible
/// questions at different granularity (`vendor-only` wrappers, `location-differs`
/// on the same keyword). The one real false positive the corpus measures is
/// recorded honestly, with the reason it is not yet fixed, rather than blessed
/// as agreement. No rule is accepted because it is convenient.
///
/// The rules are keyed by (kind, keyword). A rule that names cases owns exactly
/// those cases, so a defect with a single cause that shows up as more than one
/// difference class gets one rule per class with a shared reason.
fn known_divergences() -> Value {
    // The `changeAppSchema` amendment: `ValidatorStore.addValidator(path, true)`
    // rewrites the app schema's `required` set in place, so the vendor validates
    // a narrower document than hapx does.
    let amendment_reason = "a measured false positive, accepted only so it stays \
        visible: on the `changeAppSchema` cases the vendor's \
        `ValidatorStore.addValidator(path, true)` narrows the app schema's \
        `required` set to `bundleName`, `versionCode` and `versionName`, while \
        hapx still requires `icon` and `label` (and, on the members-only cases, \
        more of them). hapx records the amendment in the schema identity, so this \
        is an evaluation gap rather than a provenance gap. Filed for a follow-up \
        implementation issue; it is not blessed as agreement.";
    // A rule that names cases owns exactly those (case, path) pairs for its own
    // keyword, so the case list never has to repeat the keyword. The vendor
    // narrows `required` for every amendment case; hapx's extra members surface
    // either as a surplus finding or as a count difference depending on what the
    // case deletes.
    let amendment_surplus = json!([
        {"case": "app-amendment-on", "path": "app"},
        {"case": "app-amendment-on-icon-and-label-freed", "path": "app"},
    ]);
    let amendment_counts = json!([
        {"case": "app-amendment-on-missing-all", "path": "app"},
        {"case": "app-amendment-on-only-bundlename", "path": "app"},
        {"case": "app-amendment-on-only-version-code", "path": "app"},
        {"case": "app-amendment-on-only-version-name", "path": "app"},
    ]);
    json!([
        {
            "kind": "vendor-only",
            "keyword": "if",
            "hapxKeyword": "none",
            "reason": "ajv reports a failing conditional as an `if` finding naming the failing branch, in addition to the inner findings; hapx evaluates the branch itself and reports the inner keyword, or nothing when the branch's own assertions pass. The wrapper carries no information hapx does not already answer, so it is accepted and the inner findings are compared normally.",
            "cases": []
        },
        {
            "kind": "vendor-only",
            "keyword": "propertyNames",
            "hapxKeyword": "none",
            "reason": "ajv reports an undeclared member as a `propertyNames` finding on the *containing object*, together with a sibling `enum` finding at the same object path (ajv walks `propertyNames` as a sub-schema with its own `enum`). hapx has no code for this keyword at all — it answers an undeclared member as `schema-enum` on the member itself, a strictly more precise location — so the keyword-only difference and the corresponding location difference are two views of the same defect and both are accepted here. Where the schema declares no membership rule at all, hapx has nothing to report and that stays a measured false negative.",
            "cases": []
        },
        {
            "kind": "location-differs",
            "keyword": "enum",
            "hapxKeyword": "enum",
            "reason": "the same granularity trade as the propertyNames rule: ajv names the containing object, hapx names the offending member. The defect, the severity and (for a required member) the missing property all agree; only the instance path differs. The multi-branch schemas (`allOf` in module.json) make ajv report the same object several times, which accounts for the count difference recorded alongside the path.",
            "cases": []
        },
        {
            "kind": "hapx-only",
            "keyword": "schema-enum",
            "hapxKeyword": "enum",
            "reason": "the mirror of the location rule: where a member is not allowed at all for the document's shape (`pages` on a `har` module), ajv reports the object-level `propertyNames`/`enum` while hapx descends to the member and reports its *value* against the enclosing enumeration. The defect is the same and hapx's location is strictly deeper, so this is a positioning difference rather than an invented constraint.",
            "cases": []
        },
        {
            "kind": "location-differs",
            "keyword": "uniqueItems",
            "hapxKeyword": "uniqueItems",
            "reason": "ajv reports a duplicated item as `uniqueItems` on the array; hapx points at the duplicate item itself, which is the more useful answer for an editor. The array's path and the item's path name the same defect.",
            "cases": []
        },
        {
            "kind": "location-differs",
            "keyword": "required",
            "hapxKeyword": "required",
            "reason": amendment_reason,
            "cases": amendment_counts
        },
        {
            "kind": "hapx-only",
            "keyword": "schema-required",
            "hapxKeyword": "required",
            "reason": amendment_reason,
            "cases": amendment_surplus
        },
        {
            "kind": "vendor-only",
            "keyword": "enum",
            "hapxKeyword": "schema-enum",
            "reason": "a measured false negative: when a value's *type* is wrong (`apiType` is a number), ajv also reports the value against the enclosing enumeration, while hapx reports the type mismatch or nothing at all. hapx does not double-report a value that already failed a type assertion, so the vendor's extra `enum` finding has no hapx counterpart at any path. Archived, not blessed.",
            "cases": []
        }
    ])
}

/// Load the registry the differential is measured against, from the toolchain
/// the vendor baseline names.
///
/// This is the caller's seam: the registry is loaded once, here, because
/// [`SchemaRegistry`] is the load-time artefact every request reads (see the
/// `config_lsp_io` target's zero-provider-read assertions in
/// `tests/protocol/configuration/io.rs`). A measurement
/// therefore needs an installation, which is why re-measuring is opt-in while
/// replaying the committed differential is not.
pub fn registry_for(baseline: &Value, root: &Path) -> SchemaRegistry {
    let version = baseline["reference"]["devecoVersion"]
        .as_str()
        .expect("the baseline names its DevEco version")
        .to_string();
    load_registry(
        root,
        &version,
        &crate::config_lang::FsSchemaReader,
        &ConfigLimits::default(),
    )
    .registry
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(id: &str) -> Value {
        json!({
            "id": id,
            "schemaKey": "modulecheck:openharmony/pages",
            "hapxRole": "profile-main-pages",
            "dialect": "json5",
        })
    }

    fn vendor(parser_ok: bool) -> Value {
        json!({"parser": {"ok": parser_ok}})
    }

    /// The divergence this caliber exists to expose: a text the vendor's own
    /// reader accepts, hapx rejects, and the schema channel therefore answers
    /// nothing for. Both sides then report zero findings, which is why a
    /// cardinality-only comparison read it as agreement.
    #[test]
    fn a_lone_surrogate_is_recorded_as_hapx_rejecting_what_the_vendor_accepts() {
        let verdict = hapx_syntax_verdict("{\"src\":[\"\\ud800\"]}", "json5");
        assert_eq!(
            verdict["structurallyComplete"],
            json!(false),
            "the json5 crate rejects a lone escaped surrogate"
        );
        assert!(
            verdict["semanticError"]
                .as_str()
                .is_some_and(|error| error.contains("invalid escape sequence")),
            "the verdict must quote the parse failure: {verdict}"
        );
        let difference = syntax_difference(&case("syn-lone-surrogate"), &vendor(true), &verdict)
            .expect("the vendor accepts and hapx rejects: a measured divergence");
        assert_eq!(difference["direction"], json!(HAPX_REJECTS_VENDOR_ACCEPTS));
        // The rule list owns it: an unowned divergence would fail the archive
        // test, and this pins the same fact at the definition site.
        assert!(
            known_syntax_divergences()
                .as_array()
                .expect("rules")
                .iter()
                .any(
                    |rule| rule["direction"] == json!(HAPX_REJECTS_VENDOR_ACCEPTS)
                        && rule["cases"]
                            .as_array()
                            .expect("cases")
                            .contains(&json!("syn-lone-surrogate"))
                ),
            "syn-lone-surrogate must be owned by a syntax divergence rule"
        );
    }

    /// The tolerant tree's diagnostics and the semantic verdict are two different
    /// answers. A BOM is the case where the tree carries an error and the
    /// semantic parse still accepts the document, so the vendors agree and no
    /// schema answer is suppressed.
    #[test]
    fn a_bom_is_a_tree_error_the_semantic_parse_still_accepts() {
        let verdict = hapx_syntax_verdict("\u{feff}{\"src\":[\"pages/Index\"]}", "json5");
        assert_eq!(verdict["structurallyComplete"], json!(true));
        assert_eq!(verdict["semanticError"], json!(null));
        let errors = verdict["cstErrors"].as_array().expect("cstErrors");
        assert_eq!(
            errors.len(),
            1,
            "the tree reports the BOM itself: {verdict}"
        );
        assert_eq!(errors[0]["code"], json!("json5-unexpected-token"));
        assert_eq!(errors[0]["start"], json!(0));
        assert_eq!(errors[0]["end"], json!(3));
        assert_eq!(
            syntax_difference(&case("syn-bom"), &vendor(true), &verdict),
            None,
            "the vendor accepted the text and so does the semantic parse: no divergence"
        );
    }

    /// The mirror image: a clean tree with no semantic value at all. Both sides
    /// reject, so there is no divergence — and the record keeps the reason the
    /// tree alone would have mis-reported it as clean.
    #[test]
    fn an_empty_document_has_no_tree_error_and_no_semantic_value() {
        for (id, text) in [("syn-empty-text", ""), ("syn-whitespace-only", "   \n  ")] {
            let verdict = hapx_syntax_verdict(text, "json5");
            assert_eq!(verdict["structurallyComplete"], json!(false), "{id}");
            assert_eq!(verdict["cstErrors"], json!([]), "{id}");
            assert!(
                verdict["semanticError"].is_string(),
                "{id} must record why the semantic parse failed: {verdict}"
            );
            assert_eq!(
                syntax_difference(&case(id), &vendor(false), &verdict),
                None,
                "{id}: both readers reject, so the verdicts agree"
            );
        }
    }
}
