//! Opt-in keyword-coverage audit for every schema the adapter names.
//!
//! This is the *measurement* behind the coverage table in the pull request: it
//! walks `adapter_plan()` — whatever that table currently contains, so a schema
//! added by a later change is audited without touching this file — compiles each
//! schema through the real loader, and prints one row per role with the dialect,
//! the byte size, the SHA-256, the compiled node count, the keywords the schema
//! uses in subschema positions, and everything the compiler degraded.
//!
//! It reads the user's own installation, so it is `#[ignore]`d like the
//! repository's other real-toolchain oracles:
//!
//! ```text
//! HAPX_DEVECO_ROOT='/path/to/DevEco Studio.app/Contents' \
//!   cargo test -p arkts-lsp --test oracle_config_schema_coverage -- --ignored --nocapture
//! ```
//!
//! The assertions are deliberately about *this change's* claim rather than about
//! one installation's hashes: the schemas that use `if`/`then`/`else` must be
//! found with those keywords present, and none of the condition/dependency
//! keywords may still be reported as "not evaluated". The audit also records the
//! measurement it made rather than assuming one: `dependencies` is absent from
//! every adapter schema (the `dependencies` keys in the oh-package schemas are
//! manifest property names, not the JSON Schema keyword).

use std::collections::BTreeMap;

use arkts_lsp::config_lang::{
    ConfigLimits, ConfigRole, FsSchemaReader, RoleSchemaState, SchemaReader, SchemaTarget,
    adapter_plan, load_registry_with_plan,
};
use arkts_lsp_test_support::deveco;
use arkts_lsp_test_support::optin;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The keywords this audit exists for: `dependencies` in both forms,
/// `contains`, and `if`/`then`/`else`.
const AUDITED: &[&str] = &[
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "contains",
    "minContains",
    "maxContains",
    "if",
    "then",
    "else",
];

/// Every key that occurs in a subschema position, counted.
///
/// The walk mirrors the compiler's keyword dispatch: a property *name* inside
/// `properties`/`dependentSchemas` (or a `dependencies` entry that is a schema)
/// is data and opens a new schema, while a keyword's own key is counted.
fn census(value: &Value, counts: &mut BTreeMap<String, usize>) {
    let Value::Object(map) = value else {
        return;
    };
    for (key, child) in map {
        *counts.entry(key.clone()).or_insert(0) += 1;
        match key.as_str() {
            "properties" | "patternProperties" | "definitions" | "$defs" | "dependentSchemas" => {
                if let Some(entries) = child.as_object() {
                    for subschema in entries.values() {
                        census(subschema, counts);
                    }
                }
            }
            "dependencies" => {
                if let Some(entries) = child.as_object() {
                    for subschema in entries.values() {
                        if !subschema.is_array() {
                            census(subschema, counts);
                        }
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" => {
                if let Some(items) = child.as_array() {
                    for item in items {
                        census(item, counts);
                    }
                }
            }
            "items" | "additionalItems" => match child.as_array() {
                Some(items) => {
                    for item in items {
                        census(item, counts);
                    }
                }
                None => census(child, counts),
            },
            "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "additionalProperties"
            | "propertyNames" => census(child, counts),
            _ => {}
        }
    }
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn every_adapter_schema_is_audited_and_no_condition_keyword_is_dropped() {
    let root = deveco::required_root("the configuration schema keyword audit");
    let version = root
        .version()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
        .value;
    let reader = FsSchemaReader;

    // The recorded digests belong to the verified installation; the audit is
    // about this one, so a file-backed schema's digest is recomputed from the
    // bytes that are actually here.
    let mut plan = adapter_plan();
    let mut bytes_by_role: BTreeMap<ConfigRole, Vec<u8>> = BTreeMap::new();
    for entry in &mut plan {
        if let SchemaTarget::File { path } = &entry.target {
            let bytes = reader
                .read(&root.contents().join(path))
                .unwrap_or_else(|error| {
                    optin::fail_missing(&format!("{}: {error}", entry.role.name()))
                });
            entry.expected_sha256 = Sha256::digest(&bytes).into();
            bytes_by_role.insert(entry.role, bytes);
        }
    }
    let load = load_registry_with_plan(
        root.contents(),
        &plan,
        &version,
        &reader,
        &ConfigLimits::default(),
    );

    println!("| role | dialect | bytes | sha256 | nodes | keywords used (audited) | degraded |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    let mut used_any: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in &plan {
        let state = load.registry.state(entry.role);
        let Some(compiled) = load.registry.compiled(entry.role) else {
            println!(
                "| {} | - | - | - | - | - | not loaded: {:?} |",
                entry.role.name(),
                state.reason()
            );
            // Both source shapes must load on a verified installation: a file
            // beside the toolchain, and a member of the version-stamped
            // archive (`ElementResource` and — wired by —
            // `ProjectCodeLinter`). Only a `NoSchema` role is allowed to stay
            // unloaded.
            if matches!(
                entry.target,
                SchemaTarget::File { .. } | SchemaTarget::JarMember { .. }
            ) {
                panic!(
                    "{} names a vendor source but did not load: {:?}",
                    entry.role.name(),
                    state.reason()
                );
            }
            continue;
        };
        let identity = load.registry.identity(entry.role).expect("identity");
        // A file-backed role's bytes were read above. An archive-backed role's
        // member is not in `bytes_by_role` (the reader seam exposes whole files,
        // not archive members), so its own keyword census lives in the hermetic
        // `config_project_schema.rs` and in `schema::registry`'s tests; its
        // `degraded` reasons are still checked below like every other role's.
        let mut counts = BTreeMap::new();
        if let Some(bytes) = bytes_by_role.get(&entry.role)
            && let Ok(value) = serde_json::from_slice::<Value>(bytes)
        {
            census(&value, &mut counts);
        }
        for keyword in AUDITED {
            *used_any.entry(keyword).or_insert(0) += counts.get(*keyword).copied().unwrap_or(0);
        }
        let used: Vec<String> = AUDITED
            .iter()
            .filter_map(|keyword| {
                counts
                    .get(*keyword)
                    .filter(|count| **count > 0)
                    .map(|count| format!("{keyword}={count}"))
            })
            .collect();
        let bytes = bytes_by_role
            .get(&entry.role)
            .map(|bytes| bytes.len().to_string())
            .unwrap_or_else(|| "archive".to_string());
        let degraded = compiled.degraded().join("; ").replace(['\n', '\r'], " ");
        println!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            entry.role.name(),
            identity.dialect.name(),
            bytes,
            &identity.sha256_hex()[..16],
            compiled.node_count(),
            used.join(" "),
            degraded
        );

        // The claim of the change under review: these keywords are evaluated,
        // so a schema that uses one must not report it as "not evaluated".
        for reason in compiled.degraded() {
            if !reason.contains("is not evaluated") {
                continue;
            }
            for keyword in AUDITED {
                assert!(
                    !reason.contains(&format!("schema keyword {keyword} is not evaluated")),
                    "{} still reports `{keyword}` as not evaluated: {reason}",
                    entry.role.name()
                );
            }
        }
    }

    // The canary that makes the table above meaningful: the conditional family
    // is what the schemas in this installation actually use, so an installation
    // where it disappeared would make this audit vacuous.
    assert!(
        used_any.get("if").copied().unwrap_or(0) > 0
            && used_any.get("then").copied().unwrap_or(0) > 0,
        "no adapter schema uses if/then: {used_any:?}"
    );
    // `dependencies` is deliberately *not* asserted: the audit found the
    // keyword in no adapter schema, because the `dependencies` keys in the
    // oh-package schemas are manifest property names, not the JSON Schema
    // keyword. The support is exercised by the hermetic tests instead, and this
    // line records the measurement rather than assuming it.
    println!("audited keyword totals: {used_any:?}");

    // Every role the plan claims must be in a state it can explain.
    for role in ConfigRole::ALL {
        let state = load.registry.state(*role);
        if let RoleSchemaState::Unavailable { reason } = &state {
            assert!(
                !reason.is_empty(),
                "{role:?} is unavailable without a reason"
            );
        }
    }
}
