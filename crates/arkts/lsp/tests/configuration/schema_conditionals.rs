//! Hermetic coverage of the schema keywords adds: `dependencies` in
//! both its property-list and its schema form, `contains` with its
//! `minContains`/`maxContains` companions, and `if`/`then`/`else`.
//!
//! # Why these tests live here
//!
//! The unit tests next to `schema/compile.rs` and `schema/evaluate.rs` pin the
//! model and the evaluator in isolation. These tests drive the *same* pipeline
//! through `load_registry_with_plan` with a `MemSchemaReader`, so the claim
//! under test is the one the server makes: a document, a role and a schema
//! produce these diagnostics, with these ranges, from a registry that never
//! touched an installation.
//!
//! # What is covered
//!
//! - success: every keyword family together, on documents that satisfy it;
//! - boundary: empty arrays, an absent `then`, several requirements in one
//!   clause, half-written input, and a multi-byte document whose diagnostic
//!   ranges stay byte-exact;
//! - failure: a schema whose dependency is not a schema, a `then` with no `if`,
//!   a `contains` whose subschema could not be compiled, and a draft-04 schema
//!   that uses a later draft's keyword — all visible as degraded rather than as
//!   a wrong diagnostic;
//! - cleanup and budget: the node budget turns the role `Unavailable` instead of
//!   answering from a half-compiled schema, a self-recursive condition is
//!   inconclusive, and the same question asked twice gives the same answer, so a
//!   replaced registry cannot leave a stale diagnostic behind;
//! - patternProperties probe propagation: an unevaluable pattern in
//!   a condition, a `not`/`contains` probe, or a mixed compiled/unevaluable
//!   set leaves every boolean probe inconclusive while compiled patterns still
//!   select the branch their real result decides;
//! - annotation-vs-assertion separation in probes: a `deprecated`
//!   hint must not flip `if`/`then`/`else`, `anyOf`, `oneOf`, `not` or
//!   `contains`, while normal validation still shows the hint and real
//!   type/required failures still decide the match.

use std::path::Path;

use arkts_lsp::config_lang::syntax::ConfigDocument;
use arkts_lsp::config_lang::{
    CompletionCompleteness, ConfigDiagnostic, ConfigDialect, ConfigLimits, ConfigRole, Degraded,
    DiagnosticSeverity, MemSchemaReader, RolePlan, RoleSchemaState, SchemaDialect, SchemaProduct,
    SchemaRegistry, SchemaTarget, load_registry_with_plan,
};
use arkts_lsp::text::TextPosition;
use sha2::{Digest, Sha256};

/// The schema every test below drives: the three keyword families combined.
///
/// `extras` requires `kind` (property form), a present `kind` makes `extras`
/// require its own `label` (schema form), `features` must contain at least one
/// `feature.*` entry, and the `if`/`then`/`else` pair makes `features` mandatory
/// for the `complex` kind.
const COMBINED: &str = r#"{
  "type": "object",
  "properties": {
    "kind": {"type": "string", "enum": ["simple", "complex"]},
    "features": {"type": "array", "contains": {"type": "string", "pattern": "^feature\\."}},
    "extras": {"type": "object"}
  },
  "dependencies": {
    "extras": ["kind"],
    "kind": {"properties": {"extras": {"required": ["label"]}}}
  },
  "if": {"properties": {"kind": {"const": "complex"}}, "required": ["kind"]},
  "then": {"required": ["features"]},
  "else": {"properties": {"level": {"type": "integer"}}}
}"#;

/// A registry whose only loaded role is `ProjectBuildProfile`, fed `schema` from
/// memory and declared under `dialect` (the adapter refuses a mismatch).
fn registry_declaring(
    schema: &str,
    dialect: SchemaDialect,
    limits: ConfigLimits,
) -> SchemaRegistry {
    let bytes = schema.as_bytes().to_vec();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let mut reader = MemSchemaReader::new();
    reader.insert("/schema/build-profile.json", bytes);
    let plan = vec![RolePlan {
        role: ConfigRole::ProjectBuildProfile,
        product: SchemaProduct::Hvigor,
        dialect,
        expected_sha256: digest,
        target: SchemaTarget::File {
            path: "build-profile.json".to_string(),
        },
    }];
    load_registry_with_plan(Path::new("/schema"), &plan, "test", &reader, &limits).registry
}

fn registry_with(schema: &str, limits: ConfigLimits) -> SchemaRegistry {
    registry_declaring(schema, SchemaDialect::Draft07, limits)
}

fn defaults(schema: &str) -> SchemaRegistry {
    registry_with(schema, ConfigLimits::default())
}

fn validate(registry: &SchemaRegistry, text: &str) -> Vec<ConfigDiagnostic> {
    registry.validate(
        &ConfigDocument::parse(text, ConfigDialect::Json5),
        ConfigRole::ProjectBuildProfile,
    )
}

/// The diagnostic codes, in arrival order.
///
/// Named `diagnostic_codes` rather than `codes` on purpose: the shared test
/// harness already owns a `codes` driver for `lsp_types::Diagnostic`, and this
/// one reads the protocol-agnostic `ConfigDiagnostic` instead. A same-named
/// local helper would be a shadow the structure guard has to ledger.
fn diagnostic_codes(diagnostics: &[ConfigDiagnostic]) -> Vec<&'static str> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

#[test]
fn the_three_keyword_families_agree_on_documents_that_satisfy_them() {
    let registry = defaults(COMBINED);
    for text in [
        r#"{"kind": "complex", "extras": {"label": "x"}, "features": ["feature.a"]}"#,
        r#"{"kind": "simple", "extras": {"label": "x"}, "level": 2}"#,
        r#"{"kind": "simple"}"#,
    ] {
        assert_eq!(validate(&registry, text), Vec::new(), "{text}");
    }
}

#[test]
fn each_family_reports_its_own_violation_with_the_right_range() {
    let registry = defaults(COMBINED);

    let text = r#"{"kind": "complex", "extras": {"label": "x"}}"#;
    let diagnostics = validate(&registry, text);
    assert_eq!(diagnostic_codes(&diagnostics), ["schema-required"]);
    assert!(
        diagnostics[0].message.contains("features"),
        "{diagnostics:?}"
    );

    let text = r#"{"extras": {"label": "x"}}"#;
    let diagnostics = validate(&registry, text);
    let dependency = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "schema-dependency")
        .expect("the property dependency is reported");
    assert_eq!(
        &text[dependency.range], "\"extras\"",
        "the trigger's key is the exact source of the obligation"
    );

    let text = r#"{"kind": "simple", "extras": {}}"#;
    let diagnostics = validate(&registry, text);
    assert_eq!(diagnostic_codes(&diagnostics), ["schema-required"]);
    assert!(diagnostics[0].message.contains("label"), "{diagnostics:?}");

    assert_eq!(
        diagnostic_codes(&validate(
            &registry,
            r#"{"kind": "complex", "features": ["nope"]}"#
        )),
        ["schema-contains"]
    );

    // The `else` branch validates the value the condition rejected.
    assert_eq!(
        diagnostic_codes(&validate(
            &registry,
            r#"{"kind": "simple", "level": "two"}"#
        )),
        ["schema-type"]
    );
}

#[test]
fn the_boundaries_are_empty_arrays_absent_branches_and_half_written_input() {
    let registry = defaults(COMBINED);
    // An empty array has no matching item, so `contains` alone reports it.
    assert_eq!(
        diagnostic_codes(&validate(
            &registry,
            r#"{"kind": "complex", "features": []}"#
        )),
        ["schema-contains"]
    );

    // A conditional with no `then` does nothing when the condition matches.
    let no_then = r#"{"type":"object","if":{"required":["a"]},"else":{"required":["b"]}}"#;
    assert!(validate(&defaults(no_then), r#"{"a": 1}"#).is_empty());
    assert_eq!(
        diagnostic_codes(&validate(&defaults(no_then), "{}")),
        ["schema-required"]
    );

    // Several requirements in one clause: one diagnostic per missing name.
    let multiple = r#"{"type":"object","dependencies":{"a":["b","c"]}}"#;
    let diagnostics = validate(&defaults(multiple), r#"{"a": 1, "b": 2}"#);
    assert_eq!(diagnostic_codes(&diagnostics), ["schema-dependency"]);
    assert!(diagnostics[0].message.contains("`c`"), "{diagnostics:?}");

    // While the document is still being typed no schema claim may be made.
    for text in [
        r#"{"kind": "complex", "features":"#,
        r#"{"kind": "complex", "features": ["feature.a""#,
    ] {
        assert!(validate(&registry, text).is_empty(), "{text}");
    }

    // A multi-byte document keeps byte-exact ranges.
    let text = r#"{"emoji": "😀", "extras": {}}"#;
    let diagnostics = validate(&registry, text);
    let dependency = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "schema-dependency")
        .expect("reported");
    assert_eq!(&text[dependency.range], "\"extras\"");
}

#[test]
fn a_schema_problem_is_reported_as_degraded_and_never_as_a_diagnostic() {
    // A dependency value that is neither a list nor a schema compiles to
    // `Unknown`, so the check is inconclusive instead of a guess.
    let registry = defaults(r#"{"type":"object","dependencies":{"a":7}}"#);
    assert!(validate(&registry, r#"{"a": 1}"#).is_empty());
    let analysis = load_analysis(&registry, r#"{"a": 1}"#);
    assert!(
        analysis
            .iter()
            .any(|reason| reason.contains("not a schema")),
        "{analysis:?}"
    );

    // `then` with no `if` is not reachable, and says so.
    let registry = defaults(r#"{"type":"object","then":{"required":["a"]}}"#);
    let analysis = load_analysis(&registry, "{}");
    assert!(
        analysis
            .iter()
            .any(|reason| reason.contains("has no effect without `if`")),
        "{analysis:?}"
    );

    // Draft-04 does not define `if`; the schema still gets evaluated, and which
    // semantics were applied is recorded rather than assumed.
    let draft04 = registry_declaring(
        r#"{"$schema":"http://json-schema.org/draft-04/schema#","type":"object",
            "if":{"required":["a"]},"then":{"required":["b"]}}"#,
        SchemaDialect::Draft04,
        ConfigLimits::default(),
    );
    let analysis = load_analysis(&draft04, "{}");
    assert!(
        analysis
            .iter()
            .any(|reason| reason.contains("added in draft-07")),
        "{analysis:?}"
    );
}

#[test]
fn a_budget_stop_and_a_cycle_never_produce_a_diagnostic() {
    // One node over the budget: the role is `Unavailable` rather than answering
    // from a schema that was only partly compiled.
    let tiny = ConfigLimits {
        max_schema_nodes: 1,
        ..ConfigLimits::default()
    };
    let registry = registry_with(COMBINED, tiny);
    assert!(matches!(
        registry.state(ConfigRole::ProjectBuildProfile),
        RoleSchemaState::Unavailable { .. }
    ));
    assert!(validate(&registry, r#"{"a": 1}"#).is_empty());

    // A condition that refers to itself is a cycle: the branch cannot be
    // decided, so neither branch's requirement is reported.
    let recursive = r##"{"type":"object","definitions":{
        "a":{"if":{"$ref":"#/definitions/a"},"then":{"required":["thenOnly"]}}},
        "$ref":"#/definitions/a"}"##;
    assert!(validate(&defaults(recursive), "{}").is_empty());
}

#[test]
fn a_contains_the_compiler_could_not_build_stays_silent_on_a_live_array() {
    // The `contains` subschema is an unresolvable `$ref`: it compiles to
    // `Unknown`, so the match count over a non-empty array is undecidable and
    // neither the minimum nor the maximum may be claimed. If a degraded probe
    // were ever counted as a match, the `maxContains` line below would start
    // inventing violations, and these assertions would catch it.
    let registry = defaults(
        r##"{"type":"object","properties":{"list":{"type":"array",
        "contains":{"$ref":"#/definitions/missing"},"maxContains":1}}}"##,
    );
    assert!(validate(&registry, r#"{"list": [1, 2]}"#).is_empty());
    let minimum = defaults(
        r##"{"type":"object","properties":{"list":{"type":"array",
        "contains":{"$ref":"#/definitions/missing"}}}}"##,
    );
    assert!(validate(&minimum, r#"{"list": [1, 2]}"#).is_empty());

    // The provable case stays reported: an empty array can match nothing,
    // whatever the uncompiled subschema says.
    assert_eq!(
        diagnostic_codes(&validate(&minimum, r#"{"list": []}"#)),
        ["schema-contains"]
    );
}

#[test]
fn the_same_question_answers_the_same_way_and_a_replaced_registry_leaves_nothing_behind() {
    let text = r#"{"kind": "complex"}"#;
    let registry = defaults(COMBINED);
    let first = validate(&registry, text);
    assert!(!first.is_empty());
    assert_eq!(
        first,
        validate(&registry, text),
        "a query has no state to carry between calls"
    );

    // The registry a session would swap in for a toolchain without this schema
    // answers with syntax only: no diagnostic survives the replacement.
    let replaced = SchemaRegistry::empty();
    assert!(validate(&replaced, text).is_empty());
    assert!(matches!(
        replaced.state(ConfigRole::ProjectBuildProfile),
        RoleSchemaState::NoSchema { .. }
    ));
}

/// The degraded schema reasons an analysis of `text` reports.
fn load_analysis(registry: &SchemaRegistry, text: &str) -> Vec<String> {
    let analysis = registry.analyze(
        &ConfigDocument::parse(text, ConfigDialect::Json5),
        ConfigRole::ProjectBuildProfile,
        TextPosition::new(0),
    );
    analysis
        .degraded
        .iter()
        .filter_map(|degraded| match degraded {
            Degraded::Schema { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn an_uncompilable_pattern_in_a_condition_does_not_select_the_wrong_branch() {
    // a pattern the schema engines cannot evaluate must leave the
    // condition probe inconclusive rather than read as a match, so `then` is not
    // selected and no false "missing required property" diagnostic is reported.
    // The stand-in here is look-behind: neither the `regex` crate nor the bounded
    // ECMAScript engine honours it. (Look-ahead, which made evaluable, is
    // covered with its own branch-selecting tests in
    // `config_schema_ecma_pattern.rs`.)
    let schema = r#"{"type":"object",
        "if":{"properties":{"name":{"pattern":"^(?<=good).*$"}},"required":["name"]},
        "then":{"required":["extra"]}}"#;
    let registry = defaults(schema);

    // The pattern cannot be evaluated, so the condition is inconclusive.
    // Neither branch applies, and no diagnostic about `extra` may be reported.
    assert!(
        validate(&registry, r#"{"name":"bad"}"#).is_empty(),
        "an uncompilable pattern must not make the probe claim a match"
    );

    // A supported pattern still selects the correct branch.
    let supported = r#"{"type":"object",
        "if":{"properties":{"name":{"pattern":"^good$"}},"required":["name"]},
        "then":{"required":["extra"]}}"#;
    let registry = defaults(supported);
    assert_eq!(
        diagnostic_codes(&validate(&registry, r#"{"name":"good"}"#)),
        ["schema-required"],
        "a supported pattern that matches selects the then branch"
    );
    assert!(
        validate(&registry, r#"{"name":"other"}"#).is_empty(),
        "a supported pattern that does not match selects no branch (no else declared)"
    );
}

#[test]
fn an_uncompilable_pattern_property_does_not_report_additional_property_violations() {
    // When a patternProperties entry cannot be compiled and additionalProperties
    // is false, the evaluator must not report "property not allowed" for a name
    // that might match the uncompilable pattern.
    let schema = r#"{"type":"object",
        "patternProperties":{"^(?<=good).*$":{"type":"string"}},
        "additionalProperties":false}"#;
    let registry = defaults(schema);

    // The pattern cannot be evaluated, so we cannot say whether `name` is
    // allowed or not. No diagnostic may be reported.
    assert!(
        validate(&registry, r#"{"name":"value"}"#).is_empty(),
        "an uncompilable patternProperty must not become an additional-property violation"
    );
}

#[test]
fn an_uncompilable_pattern_property_in_a_condition_selects_neither_branch() {
    //  reproduction: the `if` condition is decided by probing the
    // patternProperties subschema. `(?<=a)` (look-behind) cannot be compiled by
    // either engine, so the property `a` has an unevaluable match state; the probe must
    // not read the empty diagnostics as "the condition matched" and select
    // `then`.
    let schema = r#"{"type":"object",
        "if":{"patternProperties":{"(?<=a)":{"type":"string"}},"additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;
    let registry = defaults(schema);
    assert!(
        validate(&registry, r#"{"a":123}"#).is_empty(),
        "an unevaluable patternProperties condition must select neither then nor else"
    );
    // The silence is not one-sided: `else` may not be claimed either, because
    // the condition might have matched had the pattern been evaluable.
    assert!(
        validate(&registry, r#"{"a":"text"}"#).is_empty(),
        "an unevaluable patternProperties condition must not fall through to else either"
    );

    // The same undecidability holds for the other boolean probes: `not` must
    // not claim that the forbidden shape matched, and `contains` must not
    // count an unevaluable item as a non-match (or a match).
    let negated = r#"{"type":"object",
        "not":{"patternProperties":{"(?<=a)":{"type":"string"}},"additionalProperties":false}}"#;
    assert!(
        validate(&defaults(negated), r#"{"a":123}"#).is_empty(),
        "a `not` probe over an unevaluable patternProperties must not claim a match"
    );
    let contained = r#"{"type":"object","properties":{"list":{"type":"array",
        "contains":{"patternProperties":{"(?<=a)":{"type":"string"}},
        "additionalProperties":false},"minContains":1}}}"#;
    assert!(
        validate(&defaults(contained), r#"{"list": [{"a": 123}]}"#).is_empty(),
        "an unevaluable `contains` probe must not report a missing match"
    );

    // Completion and hover degrade the same way validation does: an
    // undecided branch makes the property list explicitly incomplete. The
    // caret sits at a fresh key position inside the object the conditional
    // governs (the trailing comma keeps the path empty at the root).
    let text = r#"{"a":123, }"#;
    let analysis = registry.analyze(
        &ConfigDocument::parse(text, ConfigDialect::Json5),
        ConfigRole::ProjectBuildProfile,
        TextPosition::new((text.len() - 1) as u32),
    );
    assert!(
        analysis
            .completions
            .degraded
            .iter()
            .any(|degraded| matches!(
                degraded,
                Degraded::Schema { reason } if reason.contains("could not be decided")
            )),
        "the undecided patternProperties branch must surface as degraded: {:?}",
        analysis.completions.degraded
    );
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Truncated,
        "an undecided branch is not a complete property list"
    );
}

#[test]
fn a_conditioned_pattern_property_over_budget_stays_inconclusive_under_that_budget() {
    // The same schema whose pattern compiles under the default limits answers
    // definitively there, and inconclusively once the pattern is over the
    // byte budget: regular-expression degradation and lookahead rejection must
    // propagate the same way.
    let schema = r#"{"type":"object",
        "if":{"patternProperties":{"^abcdefgh$":{"type":"string"}},"additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;

    // Under default limits the pattern compiles, does not match `a`, and the
    // `additionalProperties: false` violation decides the condition: `else`.
    let codes = diagnostic_codes(&validate(&defaults(schema), r#"{"a":123}"#));
    assert_eq!(
        codes,
        ["schema-required"],
        "the else branch is selected for real"
    );
    assert!(
        diagnostic_messages(&validate(&defaults(schema), r#"{"a":123}"#))
            .iter()
            .any(|message| message.contains("elseKey")),
        "the real non-match must select else"
    );

    // With the pattern over a 4-byte budget it is unevaluable, so the probe
    // may claim neither branch.
    let starved = registry_with(
        schema,
        ConfigLimits {
            max_pattern_bytes: 4,
            ..ConfigLimits::default()
        },
    );
    assert!(
        validate(&starved, r#"{"a":123}"#).is_empty(),
        "an over-budget pattern must make the condition inconclusive"
    );
}

#[test]
fn compiled_pattern_properties_in_a_condition_select_the_branch_the_real_result_decides() {
    // Success half of the contract: when every pattern is evaluable the probe
    // must still choose the branch the real result dictates.
    let schema = r#"{"type":"object",
        "if":{"patternProperties":{"^a$":{"type":"string"}},"additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;
    let registry = defaults(schema);

    // The pattern matches and its schema is satisfied: condition matched,
    // `then` applies.
    let codes = diagnostic_codes(&validate(&registry, r#"{"a":"x"}"#));
    assert_eq!(codes, ["schema-required"]);
    assert!(
        diagnostic_messages(&validate(&registry, r#"{"a":"x"}"#))
            .iter()
            .any(|message| message.contains("thenKey")),
        "a matched, satisfied patternProperties condition selects then"
    );

    // The pattern matches but its schema is violated: a real failure selects
    // `else`.
    assert!(
        diagnostic_messages(&validate(&registry, r#"{"a":123}"#))
            .iter()
            .any(|message| message.contains("elseKey")),
        "a matched but violated pattern schema is a real condition failure"
    );

    // The pattern does not match and `additionalProperties: false` forbids the
    // name: also a real failure, so `else`.
    assert!(
        diagnostic_messages(&validate(&registry, r#"{"b":1}"#))
            .iter()
            .any(|message| message.contains("elseKey")),
        "a conclusive non-match plus denied additional properties selects else"
    );
}

#[test]
fn a_matched_pattern_with_an_unevaluable_sibling_validates_the_real_half_and_stays_inconclusive() {
    // Boundary of the mixed case: `^a$` compiles and matches, `(?<=b)` does
    // not compile. The matched schema is a definite requirement — a violation
    // of it is still a diagnostic — but an enclosing probe may not conclude
    // from a probe that could not see the sibling's constraints.
    let standalone = r#"{"type":"object",
        "patternProperties":{"^a$":{"type":"string"},"(?<=b)":{"type":"integer"}}}"#;
    let registry = defaults(standalone);
    let codes = diagnostic_codes(&validate(&registry, r#"{"a":123}"#));
    assert_eq!(
        codes,
        ["schema-type"],
        "the compiled, matched pattern's schema is still validated for real"
    );
    assert!(
        validate(&registry, r#"{"a":"text"}"#).is_empty(),
        "a satisfied matched schema invents nothing about the unevaluable sibling"
    );

    let conditional = r#"{"type":"object",
        "if":{"patternProperties":{"^a$":{"type":"string"},"(?<=b)":{"type":"integer"}},
              "additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;
    let registry = defaults(conditional);
    // {"a":"x"} satisfies the compiled pattern's schema, but the unevaluable
    // sibling may impose more: the probe must not claim a match.
    assert!(
        validate(&registry, r#"{"a":"x"}"#).is_empty(),
        "a match alongside an unevaluable pattern is not a conclusive condition"
    );
    // Even a definite failure of the matched schema does not rescue a claim of
    // failure for the whole condition: the convention in this module is that
    // an inconclusive walk outranks a guessed branch.
    assert!(
        validate(&registry, r#"{"a":123}"#).is_empty(),
        "an inconclusive probe selects neither branch even when the matched schema fails"
    );
}

#[test]
fn conclusive_pattern_failures_are_still_reported_after_the_propagation() {
    // Failure half: the propagation must not swallow anything a conclusively
    // evaluated pattern says. A compiled pattern that does not match a name
    // under `additionalProperties: false` is still an additional-property
    // violation, and a matched pattern whose schema is violated still reports
    // the real violation rather than the degraded silence.
    let denied = r#"{"type":"object",
        "patternProperties":{"^a$":{"type":"string"}},"additionalProperties":false}"#;
    let registry = defaults(denied);
    let codes = diagnostic_codes(&validate(&registry, r#"{"b":1}"#));
    assert_eq!(
        codes,
        ["schema-additional-property"],
        "a conclusive non-match under denied additional properties is still a violation"
    );

    let violated = r#"{"type":"object",
        "patternProperties":{"^a$":{"type":"string"}}}"#;
    let registry = defaults(violated);
    let codes = diagnostic_codes(&validate(&registry, r#"{"a":123}"#));
    assert_eq!(codes, ["schema-type"], "the pattern schema still applies");
}

#[test]
fn a_replaced_schema_leaves_the_old_inconclusive_answer_behind() {
    // Cleanup: nothing is cached across registries, so the undecided answer
    // for the lookahead schema cannot leak into a session that swapped in a
    // schema whose patterns are all evaluable — and a session without any
    // schema reports nothing at all.
    let uncertain = r#"{"type":"object",
        "if":{"patternProperties":{"(?<=a)":{"type":"string"}},"additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;
    let conclusive = r#"{"type":"object",
        "if":{"patternProperties":{"^a$":{"type":"string"}},"additionalProperties":false},
        "then":{"required":["thenKey"]},
        "else":{"required":["elseKey"]}}"#;
    let text = r#"{"a":"x"}"#;
    assert!(
        validate(&defaults(uncertain), text).is_empty(),
        "the lookahead schema answers inconclusively"
    );
    let codes = diagnostic_codes(&validate(&defaults(conclusive), text));
    assert_eq!(
        codes,
        ["schema-required"],
        "the replaced schema answers from its own evaluable patterns"
    );
    assert!(
        validate(&SchemaRegistry::empty(), text).is_empty(),
        "a role without a schema keeps no uncertainty alive"
    );
}

/// The diagnostic messages, in arrival order.
fn diagnostic_messages(diagnostics: &[ConfigDiagnostic]) -> Vec<&str> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// annotation hints must not flip a boolean probe.
// ---------------------------------------------------------------------------

/// The assertion failures of `diagnostics` — the messages an Error carries.
///
/// Warning-level hints (the `deprecated` annotation) are deliberately excluded:
/// every probe assertion below asks "did the match decision change?", and only
/// an Error answers that.
fn error_messages(diagnostics: &[ConfigDiagnostic]) -> Vec<&str> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect()
}

#[test]
fn a_deprecated_if_condition_still_selects_then() {
    //  reproduction 1: the condition carries only the `deprecated`
    // annotation. It is an annotation, not an assertion (draft 2020-12 §9.3),
    // so it matches the instance and `then` applies — the `else` requirement
    // may not be reported.
    let registry = defaults(
        r#"{"if":{"deprecated":true},"then":{"required":["a"]},"else":{"required":["b"]}}"#,
    );
    assert!(
        error_messages(&validate(&registry, r#"{"a":1}"#)).is_empty(),
        "a deprecated-only condition must select the then branch"
    );

    // The probe is symmetric: the condition matches *every* instance, so the
    // `else` branch is never the conclusion and a failing `then` is reported.
    assert_eq!(
        diagnostic_codes(&validate(&registry, r#"{"b":1}"#)),
        ["schema-required"],
        "the always-matching condition still commits to the then branch"
    );
    assert!(
        diagnostic_messages(&validate(&registry, r#"{"b":1}"#))[0].contains('a'),
        "the violation is the missing `a`, not the present `b`"
    );

    // Success and boundary again as a repeat query: the answer carries no
    // state between calls, and a registry swap leaves nothing behind.
    let first = validate(&registry, r#"{"a":1}"#);
    assert_eq!(first, validate(&registry, r#"{"a":1}"#));
    assert!(
        validate(&SchemaRegistry::empty(), r#"{"a":1}"#).is_empty(),
        "a replaced registry answers from its own schema only"
    );
}

#[test]
fn a_deprecated_if_condition_and_completion_read_the_same_branch() {
    // One decision site: the branch `validate` reports is the branch the
    // completion list is built from. Before the fix the annotation flipped the
    // probe to `else` and the completion offered `knownElse` instead.
    let registry = defaults(
        r#"{"if":{"deprecated":true},
             "then":{"properties":{"knownThen":{"type":"boolean"}}},
             "else":{"properties":{"knownElse":{"type":"string"}}}}"#,
    );
    assert!(
        error_messages(&validate(&registry, r#"{"other":1}"#)).is_empty(),
        "validation reads the then branch"
    );
    let text = r#"{"other":1, }"#;
    let analysis = registry.analyze(
        &ConfigDocument::parse(text, ConfigDialect::Json5),
        ConfigRole::ProjectBuildProfile,
        TextPosition::new((text.len() - 1) as u32),
    );
    let labels: Vec<&str> = analysis
        .completions
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.contains(&"knownThen") && !labels.contains(&"knownElse"),
        "completion reads the same then conclusion: {labels:?}"
    );
    assert_eq!(
        analysis.completions.completeness,
        CompletionCompleteness::Complete
    );
}

#[test]
fn a_deprecated_contains_subschema_still_matches() {
    //  reproduction 2: the `contains` subschema is a real type match
    // plus a `deprecated` hint; the hint may not make the item count as
    // unmatched.
    let registry = defaults(r#"{"type":"array","contains":{"type":"string","deprecated":true}}"#);
    assert!(
        validate(&registry, r#"["x"]"#).is_empty(),
        "a deprecated `contains` subschema still matches"
    );

    // Nested deprecated properties inside the probed subschema are annotations
    // on the descent as well: the item matches, so `contains` is satisfied.
    let nested = defaults(
        r#"{"type":"array","contains":{"type":"object",
        "properties":{"tag":{"deprecated":true}},"required":["tag"]}}"#,
    );
    assert!(
        validate(&nested, r#"[{"tag":1}]"#).is_empty(),
        "a deprecated property inside a `contains` probe must not veto the match"
    );

    // The failure side is untouched: an item that really misses the declared
    // type still counts as a non-match.
    assert_eq!(
        diagnostic_codes(&validate(&registry, r#"[1]"#)),
        ["schema-contains"],
        "a genuine type failure still breaks the contains match"
    );
}

#[test]
fn combinators_ignore_deprecated_hints_but_obey_real_failures() {
    // anyOf: the first branch passes every assertion and carries a deprecated
    // hint; the second does not apply. Before the fix both branches "failed".
    let any_of = defaults(
        r#"{"anyOf":[{"type":"object","properties":{"k":{"type":"integer","deprecated":true}},
        "required":["k"]},{"type":"string","deprecated":true}]}"#,
    );
    assert!(
        validate(&any_of, r#"{"k":1}"#).is_empty(),
        "a passing branch with a deprecated property must satisfy anyOf"
    );
    assert_eq!(
        diagnostic_codes(&validate(&any_of, "123")),
        ["schema-any-of"],
        "every branch really failing still reports the anyOf violation"
    );

    // oneOf: exactly one branch matches although both carry deprecated hints.
    let one_of = defaults(r#"{"oneOf":[{"type":"object","deprecated":true},{"type":"array"}]}"#);
    assert!(
        validate(&one_of, "{}").is_empty(),
        "a deprecated branch still counts as the single match"
    );
    assert_eq!(
        diagnostic_codes(&validate(&one_of, "123")),
        ["schema-one-of"],
        "zero real matches still reports the oneOf violation"
    );

    // not: the negated shape has a deprecated hint and matches, so the
    // prohibition must be reported — the hint may not silence it.
    let negated = defaults(r#"{"not":{"type":"object","deprecated":true}}"#);
    assert_eq!(
        diagnostic_codes(&validate(&negated, "{}")),
        ["schema-not"],
        "a matching negated shape with a deprecated hint still forbids the value"
    );
    assert!(
        validate(&negated, "123").is_empty(),
        "a negated shape that really fails still allows the value"
    );
}

#[test]
fn a_real_failure_inside_a_deprecated_laden_condition_still_breaks_the_match() {
    // The annotation filter must not swallow assertions: the condition mixes a
    // deprecated hint with a definite type failure, so `else` is the conclusion
    // and the missing `elseKey` is reported against `else`, not against `then`.
    let registry = defaults(
        r#"{"if":{"type":"array","deprecated":true},
             "then":{"required":["thenKey"]},
             "else":{"required":["elseKey"]}}"#,
    );
    let diagnostics = validate(&registry, r#"{"a":1}"#);
    assert_eq!(diagnostic_codes(&diagnostics), ["schema-required"]);
    assert_eq!(
        diagnostic_messages(&diagnostics),
        ["missing required property `elseKey`"]
    );
}

#[test]
fn the_deprecation_hint_survives_normal_validation() {
    // The fix silences annotations inside probes only. A schema that *applies*
    // to the value still surfaces the hint as a Warning, repeat queries give
    // the same answer, and a schema swap leaves nothing behind.
    let registry = defaults(r#"{"properties":{"old":{"type":"integer","deprecated":true}}}"#);
    let diagnostics = validate(&registry, r#"{"old":7}"#);
    assert_eq!(diagnostic_codes(&diagnostics), ["schema-deprecated"]);
    assert_eq!(
        diagnostics[0].severity,
        DiagnosticSeverity::Warning,
        "the hint stays a hint"
    );
    assert_eq!(
        diagnostic_messages(&diagnostics),
        ["`old` is deprecated by the schema"]
    );
    assert_eq!(diagnostics, validate(&registry, r#"{"old":7}"#));
    assert!(validate(&SchemaRegistry::empty(), r#"{"old":7}"#).is_empty());
}

#[test]
fn annotations_do_not_weaken_fail_closed_probes() {
    // A condition that recurses into itself is a cycle: even with the
    // annotation suppression, neither branch may be committed to, so no
    // assertion Error may appear.
    let recursive = r##"{"type":"object","definitions":{
        "a":{"deprecated":true,"if":{"$ref":"#/definitions/a"},"then":{"required":["thenOnly"]}}},
        "$ref":"#/definitions/a"}"##;
    assert!(
        error_messages(&validate(&defaults(recursive), "{}")).is_empty(),
        "a cyclic condition with a deprecated hint stays inconclusive"
    );

    // A degraded subschema inside a probe stays fail-closed even when the same
    // subschema carries a hint: the count over a live array is undecidable.
    let unknown = defaults(
        r##"{"type":"object","properties":{"list":{"type":"array",
        "contains":{"$ref":"#/definitions/missing"}},"required":["list"]}}"##,
    );
    assert!(
        error_messages(&validate(&unknown, r#"{"list":[1,2]}"#)).is_empty(),
        "a degraded contains subschema must not be claimed as a match or a miss"
    );

    // A diagnostic-budget stop inside a probe stays inconclusive even though
    // the probe no longer spends budget on annotations: two missing requireds
    // over a one-slot budget decide nothing, so neither branch is committed.
    let tiny = ConfigLimits {
        max_diagnostics: 1,
        ..ConfigLimits::default()
    };
    let budgeted = registry_with(
        r#"{"if":{"deprecated":true,"required":["x","y"]},
            "then":{"required":["thenOnly"]},
            "else":{"required":["elseOnly"]}}"#,
        tiny,
    );
    assert!(
        error_messages(&validate(&budgeted, "{}")).is_empty(),
        "a budget-stopped probe stays inconclusive with annotations present"
    );
}
